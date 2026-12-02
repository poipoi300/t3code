//! The app-wide AddProjectToMachineDialog host and its session-bound form.
use std::rc::Rc;

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    navigation::add_project_to_machine::{
        CloneProtocol, MachineClone, MachineTarget, SourceProject, StartedClone,
        clone_url_for_protocol, clone_url_protocol, machine_targets,
    },
    platform::Platform,
    services::settings::panels::resolve_pasted_path,
    types::EnvironmentId,
    workspace::ProjectKey,
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{
        services::navigation::ignored_files_client,
        tasks::{TaskOwner, watch},
    },
    screens::{
        add_project::{self, IgnoredFilesClient},
        project_clone_toasts::{FileCopy, set_file_copy},
    },
    state::nav::{Route, navigator},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            FooterVariant, MaxWidth, PopupOptions, dialog, dialog_description, dialog_footer,
            dialog_header, dialog_panel, dialog_popup, dialog_title,
        },
        icon::{Icon, icon_with_class},
        select::{self, SelectItem, SelectProps},
        toast::{self, ToastOptions, Variant},
    },
};

#[derive(Clone)]
struct Request {
    source: ProjectKey,
    target: Option<EnvironmentId>,
    nonce: u64,
}

#[derive(Clone, Default)]
struct MachineRequest(Option<Request>);

#[derive(Clone, Default)]
struct MachineNonce(u64);

type StartClone = Rc<
    dyn Fn(
        MachineTarget,
        String,
        String,
    ) -> LocalBoxFuture<'static, Result<StartedClone, ClientError>>,
>;

type OpenDraft = Rc<
    dyn Fn(
        ProjectKey,
        Option<String>,
    ) -> LocalBoxFuture<'static, Result<Option<String>, ClientError>>,
>;

struct Transfer {
    source: SourceProject,
    source_exists: Rc<dyn Fn() -> bool>,
    targets: Rc<dyn Fn() -> Vec<MachineTarget>>,
    ignored: Rc<dyn IgnoredFilesClient>,
    changes: LocalBoxStream<'static, ()>,
    start: StartClone,
    open: OpenDraft,
}

#[derive(Clone)]
pub(crate) struct MachineDialogRuntime {
    changes: Signal<u64>,
    available: Rc<dyn Fn(&ProjectKey) -> bool>,
    prepare: Rc<dyn Fn(ProjectKey) -> Result<Transfer, ClientError>>,
}

impl MachineDialogRuntime {
    pub(crate) fn can_open(&self, project: &ProjectKey) -> bool {
        self.changes.get();
        (self.available)(project)
    }
}

pub(crate) fn provide<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) {
    let changes = signal(0u64);
    let mut store = client.store().subscribe();
    let mut connection = client.changes();
    watch(async move {
        loop {
            futures::select! {
                change = store.next().fuse() => if change.is_none() { break; },
                change = connection.next().fuse() => if change.is_none() { break; },
            }
            changes.update(|version| *version = version.wrapping_add(1));
        }
    });
    let available = client.clone();
    let client = client.clone();
    provide_context(MachineDialogRuntime {
        changes,
        available: Rc::new(move |key| !machine_targets(&available, key).is_empty()),
        prepare: Rc::new(move |key| {
            let machine: MachineClone<P> = client.machine_clone(key)?;
            let source = machine.source().clone();
            let updates = machine.changes();
            let ignored = machine.ignored();
            let start = machine.clone();
            let silencer = use_context::<super::project_clone_toasts::CloneToastSilencer>();
            let open = machine.clone();
            let exists = machine.clone();
            Ok(Transfer {
                source,
                source_exists: Rc::new(move || exists.source_exists()),
                targets: Rc::new(move || machine.targets()),
                ignored: ignored_files_client(ignored),
                changes: updates,
                start: Rc::new(move |target, remote, path| {
                    let machine = start.clone();
                    let silencer = silencer.clone();
                    async move {
                        machine
                            .start_with_silencer(target, remote, path, |key| {
                                if let Some(silencer) = &silencer {
                                    (silencer.0)(key);
                                }
                            })
                            .await
                    }
                    .boxed_local()
                }),
                open: Rc::new(move |key, draft| {
                    let open = open.clone();
                    async move { open.open_draft(key, draft).await }.boxed_local()
                }),
            })
        }),
    });
}

/// Open the application-wide transfer dialog for a project.
pub fn open(project: ProjectKey, target: Option<EnvironmentId>) {
    if !use_context::<MachineDialogRuntime>().is_some_and(|runtime| runtime.can_open(&project)) {
        return;
    }
    let nonce = global::<MachineNonce>();
    nonce.update(|nonce| nonce.0 = nonce.0.wrapping_add(1));
    global::<MachineRequest>().set(MachineRequest(Some(Request {
        source: project,
        target,
        nonce: nonce.get_untracked().0,
    })));
}

pub(crate) fn action(project: ProjectKey) -> AnyElement {
    let runtime = use_context::<MachineDialogRuntime>();
    dynamic(move || {
        let runtime = runtime.as_ref()?;
        if !runtime.can_open(&project) {
            return None;
        }
        let project = project.clone();
        Some(
            button(
                ButtonContent::Label(t("Add to another machine")),
                ButtonVariant::GhostMuted,
                ButtonSize::Xs,
                || false,
                move || open(project.clone(), None),
            )
            .into_element(),
        )
    })
    .into_element()
}

pub(crate) fn host() -> AnyElement {
    let Some(runtime) = use_context::<MachineDialogRuntime>() else {
        return view().into_element();
    };
    let request = global::<MachineRequest>();
    let tasks = TaskOwner::here();
    dynamic(move || {
        let open = request.with(|request| request.0.clone())?;
        let transfer = match (runtime.prepare)(open.source.clone()) {
            Ok(value) => value,
            Err(_) => return None,
        };
        Some(untracked(|| machine_dialog(open, transfer, request, tasks)))
    })
    .into_element()
}

fn machine_dialog(
    request: Request,
    transfer: Transfer,
    pending_request: Signal<MachineRequest>,
    tasks: TaskOwner,
) -> AnyElement {
    let current = move || {
        pending_request.with_untracked(|pending| {
            pending
                .0
                .as_ref()
                .is_some_and(|pending| pending.nonce == request.nonce)
        })
    };
    let close = Rc::new(move || {
        if current() {
            pending_request.set(MachineRequest::default());
        }
    });
    let is_open = signal(true);
    let busy = signal(false);
    let error = signal(None::<Text>);
    let path_override = signal(None::<String>);
    let count = signal(0);
    let loading = signal(transfer.source.can_list_files);
    let targets = signal((transfer.targets)());
    let target = signal(targets.with_untracked(|targets| {
        request
            .target
            .and_then(|id| targets.iter().find(|target| target.environment == id))
            .or_else(|| targets.first())
            .cloned()
    }));
    let destination = computed(move || {
        path_override.get().unwrap_or_else(|| {
            target.with(|target| {
                target
                    .as_ref()
                    .map_or_else(String::new, |target| target.default_path.clone())
            })
        })
    });
    let mut changes = transfer.changes;
    let close_missing = close.clone();
    watch(async move {
        while changes.next().await.is_some() {
            if !(transfer.source_exists)() {
                close_missing();
                return;
            }
            let next = (transfer.targets)();
            let previous = target.get_untracked();
            if previous.is_none() {
                target.set(next.first().cloned());
            } else if let Some(previous) = previous
                && !next.contains(&previous)
            {
                error.set(Some(Text::client_key(
                    ClientError::SessionChanged.to_string(),
                )));
            }
            targets.set(next);
        }
    });
    let remote = stored(transfer.source.remote_url);
    let protocol = signal(clone_url_protocol(&remote.get()));
    let displayed_url = computed(move || {
        let remote = remote.get();
        protocol
            .get()
            .and_then(|protocol| clone_url_for_protocol(&remote, protocol))
            .unwrap_or(remote)
    });
    let protocols = [CloneProtocol::Ssh, CloneProtocol::Https];
    let show_protocols = protocols
        .iter()
        .all(|protocol| clone_url_for_protocol(&remote.get(), *protocol).is_some());
    let name = transfer.source.name;
    let source_path = transfer.source.path;
    let source_label = transfer.source.label;
    let ignored = transfer.source.can_list_files.then_some(transfer.ignored);
    let path_input = element_ref();
    let nav = navigator();
    let start = transfer.start;
    let open_destination = transfer.open;
    let done = close.clone();
    let submit = Rc::new(move || {
        if busy.get_untracked() || loading.get_untracked() {
            return;
        }
        let Some(selected) = target.get_untracked() else {
            return;
        };
        let proposed = destination.get_untracked();
        if t3_contracts::wire::trim_js(&proposed).is_empty() {
            error.set(Some("Choose a folder on the other machine.".into()));
            return;
        }
        busy.set(true);
        error.set(None);
        let job = start(selected.clone(), displayed_url.get_untracked(), proposed);
        let done = done.clone();
        let open_destination = open_destination.clone();
        let origin = nav.top();
        tasks.spawn(async move {
            match job.await {
                Ok(started) => {
                    if let Some(copy) = started.copy {
                        let project = started.project.clone();
                        set_file_copy(project.clone(), Some(FileCopy::Running));
                        tasks.spawn(async move {
                            let failures = copy.run.await;
                            let result = (!failures.is_empty()).then(|| FileCopy::Failed {
                                title: tr(
                                    "Could not copy {count} {files} to {machine}",
                                    &[
                                        ("count", Value::Int(failures.len() as i64)),
                                        (
                                            "files",
                                            Value::Text(t(if failures.len() == 1 {
                                                "file"
                                            } else {
                                                "files"
                                            })),
                                        ),
                                        ("machine", Value::Text(copy.target_label)),
                                    ],
                                ),
                                failures,
                            });
                            set_file_copy(project, result);
                        });
                    }
                    if !current() {
                        return;
                    }
                    done();
                    let draft = if let Route::Draft(id) = &origin {
                        Some(id.clone())
                    } else {
                        None
                    };
                    match open_destination(started.project, draft).await {
                        Ok(Some(id)) if nav.top() == origin => nav.open(Route::Draft(id)),
                        Err(error) => {
                            toast::toast_manager().add(ToastOptions {
                                variant: Variant::Error,
                                title: "Failed to open project".into(),
                                description: Some(Text::client_key(error.to_string())),
                                ..Default::default()
                            });
                        }
                        _ => {}
                    }
                }
                Err(failure) if current() => {
                    busy.set(false);
                    error.set(Some(Text::client_key(failure.to_string())));
                    if matches!(failure, ClientError::SessionChanged) {
                        // After explicit review, the same machine may be selected on its new session.
                        if let Some(replacement) = targets.with_untracked(|targets| {
                            targets
                                .iter()
                                .find(|target| target.environment == selected.environment)
                                .cloned()
                        }) {
                            target.set(Some(replacement));
                        }
                    }
                }
                Err(failure) => {
                    toast::report_interrupted_write(&failure);
                }
            }
        });
    });
    dialog(is_open, move |state| {
        let dismiss = close.clone();
        state.on_open_change(move |open| if !open { dismiss(); });
        dialog_popup(state, PopupOptions { initial_focus: Some(path_input), max_width: MaxWidth::Xl, ..Default::default() }, move || {
            let name = name.clone();
            let cancel = close.clone();
            let submit_path = submit.clone();
            let submit_button = submit.clone();
            let path_label = move || tr("Folder on {machine}", &[("machine", Value::Text(
                target.with(|target| target.as_ref().map_or_else(|| t("the other machine"), |target| target.label.clone()))
            ))]);
            let selected_label = move || target.with(|target| target.as_ref().map_or_else(
                || t("No machine available"), |target| target.label.clone()));
            let mut toggles = view().app_class(tw("flex items-center gap-1"));
            if show_protocols {
                for (choice, label) in [(CloneProtocol::Ssh, "SSH"), (CloneProtocol::Https, "HTTPS")] {
                    toggles = toggles.child(button(ButtonContent::Label(t(label)), ButtonVariant::Outline, ButtonSize::Xs,
                        move || busy.get() || protocol.get() == Some(choice),
                        move || protocol.set(Some(choice))));
                }
            }
            let files = ignored.clone();
            view().test_id("add-project-to-machine-dialog")
                .child(dialog_header(state, view().flex_col()
                    .child(dialog_title(state, || "Add to another machine".into()))
                    .child(dialog_description(state, move || Text::content(tr(
                        "Clone {name} and bring the local files git does not track.",
                        &[("name", Value::Text(name.clone()))],
                    ))))))
                .child(dialog_panel(state, view().app_class(tw("flex flex-col gap-4"))
                    .child(view().app_class(tw("flex items-start gap-3"))
                        .child(view().app_class(tw("min-w-0 flex-1 flex-col"))
                            .child(text(source_label.clone()))
                            .child(text(source_path.clone()).app_class(tw("truncate font-mono text-muted-foreground text-xs"))))
                        .child(view().app_class(tw("flex flex-col items-center text-muted-foreground text-xs"))
                            .child(text(t("git clone")))
                            .child(icon_with_class(Icon::ArrowRight, "size-4"))
                            .child(text(move || match count.get() {
                                0 => t("no files"),
                                1 => t("+ 1 file"),
                                count => tr("+ {count} files", &[("count", Value::Int(count as i64))]),
                            })))
                        .child(view().app_class(tw("min-w-0 flex-1 flex-col"))
                            .child(dynamic(move || {
                                if targets.with(|targets| targets.len()) <= 1 {
                                    return text(selected_label).into_element();
                                }
                                let mut props = SelectProps::new(t("Machine to add the project to"));
                                props.items = computed(move || targets.with(|targets| targets.iter().map(|target| {
                                    SelectItem::new(target.environment.0.clone(), target.label.clone())
                                }).collect())).into();
                                props.value = computed(move || target.with(|target| {
                                    select::Value::Controlled(target.as_ref().map(|target| target.environment.0.clone().into()))
                                })).into();
                                props.disabled = busy.into();
                                select::select(props, move |value| {
                                    if busy.get_untracked() { return; }
                                    let Some(value) = value else { return; };
                                    target.set(targets.with_untracked(|targets| targets.iter()
                                        .find(|target| target.environment.0 == value.as_str()).cloned()));
                                    error.set(None);
                                }).into_element()
                            }))
                            .child(text(move || destination.get()).app_class(tw("truncate font-mono text-muted-foreground text-xs")))))
                    .child(view().app_class(tw("flex flex-col gap-1.5"))
                        .child(text(t("Clone over")))
                        .child(toggles)
                        .child(text(move || displayed_url.get()).app_class(tw("truncate font-mono text-muted-foreground text-xs"))))
                    .child(view().app_class(tw("flex flex-col gap-1.5"))
                        .child(text(path_label))
                        .child(crate::ui::input::editable_input().element_ref(&path_input)
                            .label(path_label).value(move || destination.get()).disabled(move || busy.get())
                            .on_change(move |path: &str| if !busy.get_untracked() {
                                path_override.set(Some(resolve_pasted_path(&destination.get_untracked(), path)));
                            })
                            .on_submit(move |_: &str| submit_path())
                            .submit_behavior(SubmitBehavior::Submit)))
                    .children(files.map(|files| add_project::ignored_files_with_state(files, move |value| {
                        count.set(value.selected_count);
                        loading.set(value.base_loading);
                    })))
                    .child(dynamic(move || error.get().map(|message| text(message.resolve()).role(AccessibilityRole::Alert))))))
                .child(dialog_footer(state, FooterVariant::Default, view().app_class(tw("flex items-center gap-2"))
                    .child(button(ButtonContent::Label(t("Cancel")), ButtonVariant::Outline, ButtonSize::Default,
                        || false, move || cancel()))
                    .child(dynamic(move || {
                        let submit = submit_button.clone();
                        let label = if busy.get() { t("Starting…") } else {
                            tr("Clone to {machine}", &[("machine", Value::Text(
                                target.with(|target| target.as_ref().map_or_else(|| t("machine"), |target| target.label.clone()))
                            ))])
                        };
                        button(ButtonContent::Label(label), ButtonVariant::Default, ButtonSize::Default,
                            move || busy.get() || loading.get() || target.get().is_none(),
                            move || submit())
                    }))))
        })
    }).into_element()
}
