//! Port of apps/web/src/components/CommandPalette.tsx add-project and useNewProject.ts.

use std::rc::Rc;

use futures::{StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::{keymap::When, prelude::*};

use super::new_thread::Destination;
use crate::i18n::{Text, Value, t, tr};
use crate::state::nav::{Route, navigator};
use crate::theme::{cn, palette, tw};
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::dialog::{PopupOptions, dialog, dialog_popup};
use crate::ui::icon::{Icon, icon};
use crate::ui::toast::{ToastOptions, Variant, stacked_thread_toast, toast_manager};

#[derive(Clone, Debug, PartialEq)]
pub struct IgnoredFileChoice {
    pub file: t3_contracts::project::ProjectIgnoredFile,
    pub size_label: Text,
    pub selected: bool,
    pub disabled: bool,
    pub too_large: bool,
    pub invalid_path: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IgnoredFilesView {
    pub query: String,
    pub can_search: bool,
    pub show_search: bool,
    pub loading: bool,
    pub searching: bool,
    pub truncated: bool,
    pub all_shown_selected: bool,
    pub selected_summary: String,
    pub selected_count: usize,
    pub base_loading: bool,
    pub error: Option<Text>,
    pub files: Vec<IgnoredFileChoice>,
}

/// Selection, default picks, totals and the debounced server query belong to t3-client.
pub trait IgnoredFilesClient {
    fn watch(&self) -> LocalBoxStream<'static, Rc<IgnoredFilesView>>;
    fn set_query(&self, query: String) -> Result<(), Text>;
    fn toggle_file(&self, path: &str, checked: bool) -> Result<(), Text>;
    fn toggle_shown(&self) -> Result<(), Text>;
}

/// Port of AddProjectToMachineDialog.tsx's Copy ignored files section and IgnoredFileRow.
pub fn ignored_files(client: Rc<dyn IgnoredFilesClient>) -> AnyElement {
    ignored_files_with_state(client, |_| {})
}

pub(super) fn ignored_files_with_state(
    client: Rc<dyn IgnoredFilesClient>,
    on_change: impl Fn(&IgnoredFilesView) + 'static,
) -> AnyElement {
    let mut changes = client.watch();
    let current = signal(None::<Rc<IgnoredFilesView>>);
    let error = signal(None::<Text>);
    crate::runtime::tasks::watch(async move {
        while let Some(value) = changes.next().await {
            on_change(&value);
            current.set(Some(value));
        }
    });
    let client = stored(client);
    view().app_class(tw("flex flex-col gap-1.5"))
        .child(view().app_class(tw("flex items-center gap-2"))
            .child(text(t("Copy ignored files")).app_class(tw("flex-1")))
            .child(text(move || current.get().filter(|value| value.files.iter().any(|file| !file.too_large && !file.invalid_path))
                .map_or_else(String::new, |value| value.selected_summary.clone()))
                .app_class(tw("text-muted-foreground text-xs")))
            .child(dynamic(move || current.get().filter(|value| value.files.iter().any(|file| !file.too_large && !file.invalid_path)).map(|value| {
                button(ButtonContent::Label(if value.all_shown_selected { t("None") } else { t("All") }),
                    ButtonVariant::Ghost, ButtonSize::Xs, || false, move || {
                        if let Err(message) = client.get().toggle_shown() { error.set(Some(message)); }
                    })
            }))))
        .child(dynamic(move || current.get().filter(|value| value.can_search && value.show_search).map(|_| {
            crate::ui::input::editable_input().label(t("Search ignored files"))
                .placeholder(t("Search ignored files"))
                .value(move || current.get().map_or_else(String::new, |value| value.query.clone()))
                .on_change(move |query: &str| {
                    if current.get_untracked().is_some_and(|value| value.can_search)
                        && let Err(message) = client.get().set_query(query.into()) { error.set(Some(message)); }
                })
                // This is never a form submit; Enter cannot trigger the clone operation.
                .on_submit(|_: &str| {})
                .submit_behavior(SubmitBehavior::Submit)
        })))
        .child(dynamic(move || {
            let Some(value) = current.get() else { return Some(text(t("Finding ignored files…")).into_element()); };
            if let Some(message) = error.get().or_else(|| value.error.clone()) {
                return Some(text(message.resolve()).role(AccessibilityRole::Alert).app_class(tw("text-destructive-foreground text-xs")).into_element());
            }
            if !value.files.is_empty() { return None; }
            Some(text(if value.loading { t("Finding ignored files…") } else if value.searching {
                t("No ignored files match.")
            } else { t("No ignored files to copy.") }).app_class(tw("text-muted-foreground text-xs")).into_element())
        }))
        .child(when(move || error.get().is_none() && current.get().is_some_and(|value| value.error.is_none() && !value.files.is_empty()), move || {
            scroll().app_class(tw("max-h-52 rounded-md border"))
            .child(dynamic(move || {
                let mut rows = view();
                let Some(value) = current.get() else { return rows; };
                for (index, choice) in value.files.iter().enumerate() {
                    let path = choice.file.path.0.clone();
                    let current_path = path.clone();
                    let disabled_path = path.clone();
                    rows = rows.child(view().app_class(tw(&cn([
                        Some("flex cursor-pointer items-center gap-2 px-2.5 py-1.5 text-sm"),
                        (index + 1 < value.files.len()).then_some("border-b"),
                        choice.disabled.then_some("cursor-not-allowed opacity-64"),
                    ])))
                        // UI-FORM's Checkbox translates runtime labels; file paths are content.
                        .child(nsh_base::checkbox().accessibility_label(Some(path.clone().into()))
                            .checked(move || current.get().is_some_and(|value| value.files.iter().any(|file| file.file.path.0 == current_path && file.selected)))
                            .disabled(move || current.get().is_none_or(|value| value.files.iter().find(|file| file.file.path.0 == disabled_path).is_none_or(|file| file.disabled)))
                            .on_change(move |checked: &bool| {
                                if current.get_untracked().is_some_and(|value| value.files.iter().any(|file| file.file.path.0 == path && !file.disabled))
                                    && let Err(message) = client.get().toggle_file(&path, *checked) { error.set(Some(message)); }
                            }))
                        .child(text(if choice.invalid_path {
                            format!("{}: {}", choice.file.path.0, choice.size_label.resolve())
                        } else {
                            choice.file.path.0.clone()
                        }).app_class(tw("min-w-0 flex-1 truncate font-mono text-xs")))
                        .children((!choice.invalid_path).then(|| text(choice.size_label.resolve()).app_class(tw("shrink-0 text-muted-foreground text-xs tabular-nums")))));
                }
                rows
            }))
        }))
        .child(dynamic(move || current.get().filter(|value| value.truncated).map(|value| {
            text(if value.can_search {
                tr("Showing the first {count} files. Search to find the rest.", &[("count", Value::Int(value.files.len() as i64))])
            } else { tr("Showing the first {count} files.", &[("count", Value::Int(value.files.len() as i64))]) })
                .app_class(tw("text-muted-foreground text-xs"))
        })))
        .child(text(t("Files are copied after the clone finishes. Folders git ignores whole, like node_modules, are left out."))
            .app_class(tw("text-muted-foreground text-xs")))
        .into_element()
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

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectItem {
    pub id: String,
    pub title: Text,
    pub description: Option<Text>,
    pub icon: Icon,
    pub disabled: bool,
    pub setup_required: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectGroup {
    pub label: Text,
    pub items: Vec<ProjectItem>,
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
        icon: Icon,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct AddProjectView {
    pub revision: u64,
    pub step: Step,
    pub query: String,
    pub placeholder: Text,
    pub groups: Vec<ProjectGroup>,
    pub summary: Option<Summary>,
    pub can_submit: bool,
    pub can_report_unavailable: bool,
    pub submit_label: Text,
    pub submit_accessibility: Text,
    pub can_go_back: bool,
    pub folder_picker_label: Option<Text>,
    pub can_pick_folder: bool,
    pub loading_folders: bool,
    pub error: Option<Text>,
    pub empty_message: Option<Text>,
}

impl AddProjectView {
    fn can_submit_in(&self, palette: bool) -> bool {
        self.can_submit || (palette && self.can_report_unavailable)
    }
}

/// Adapter for client-owned creation, path resolution, permissions, projection waits and drafts.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishChoice {
    pub kind: String,
    pub label: Text,
}
#[derive(Clone, Debug, PartialEq)]
pub struct PublishingView {
    pub title: Text,
    pub description: Text,
    pub selected: String,
    pub targets: Vec<PublishChoice>,
    pub publishes: bool,
    pub can_change: bool,
}
pub enum SubmitFailure {
    Inline(Text),
    Toast { title: Text, message: Text },
    Cancelled,
}

type ProjectSubmission = LocalBoxFuture<'static, Result<Option<Destination>, SubmitFailure>>;

pub trait AddProjectClient {
    /// Emits current state first; dropping the stream releases this flow's demand.
    fn watch(&self) -> LocalBoxStream<'static, Rc<AddProjectView>>;
    fn completed(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::pending().boxed_local()
    }
    fn publishing(&self) -> LocalBoxStream<'static, Option<Rc<PublishingView>>> {
        futures::stream::pending().boxed_local()
    }
    fn set_publishing(&self, _publishes: bool, _kind: Option<String>) -> Result<(), Text> {
        Err(Text::client_key(
            t3_client::ClientError::Unsupported("new-project publication").to_string(),
        ))
    }
    fn set_route(&self, _route: &Route) {}
    fn complete_path(&self, _highlighted: Option<String>) -> Result<(), Text> {
        Ok(())
    }
    fn set_query(&self, query: String) -> Result<(), Text>;
    fn select_item(&self, id: &str) -> LocalBoxFuture<'static, Result<Option<Destination>, Text>>;
    fn back(&self) -> Result<(), Text>;
    fn submit(&self, revision: u64) -> LocalBoxFuture<'static, Result<Option<Destination>, Text>>;
    fn submit_for_palette(&self, revision: u64) -> ProjectSubmission {
        use futures::FutureExt;
        self.submit(revision)
            .map(|result| result.map_err(SubmitFailure::Inline))
            .boxed_local()
    }
    fn submit_picked_folder(&self, _revision: u64, _path: String) -> ProjectSubmission {
        Box::pin(async { Ok(None) })
    }
}

#[derive(Clone)]
pub struct AddProjectRuntime(pub Rc<dyn AddProjectClient>);

pub fn screen() -> AnyElement {
    let Some(client) = use_context::<AddProjectRuntime>() else {
        // The demo has no creation service; no unsupported message is invented here.
        debug_assert!(
            use_context::<crate::runtime::Rt>().is_none_or(|rt| rt.backend().client().is_none()),
            "AddProjectRuntime is not provided: app::provide_client_services provides it with the client"
        );
        return view().flex_1().into_element();
    };
    command_palette_add_project(client.0)
}

fn new_project_publication(
    current: Signal<Option<Rc<PublishingView>>>,
    client: Stored<Rc<dyn AddProjectClient>>,
    busy: Signal<bool>,
    error: Signal<Option<Text>>,
) -> AnyElement {
    use crate::ui::select::{self, SelectItem, SelectProps};
    let mut row = view()
        .app_class(tw("flex items-center gap-2 px-4 py-3"))
        .child(
            view()
                .app_class(tw("min-w-0 flex-1 flex-col"))
                .child(text(move || {
                    current
                        .get()
                        .map_or_else(String::new, |value| value.title.resolve().to_string())
                }))
                .child(
                    text(move || {
                        current.get().map_or_else(String::new, |value| {
                            value.description.resolve().to_string()
                        })
                    })
                    .app_class(tw("text-muted-foreground text-xs")),
                ),
        );
    if current
        .get_untracked()
        .is_some_and(|value| value.targets.len() > 1)
    {
        let mut props = SelectProps::new(t("Host for the new repository"));
        props.size = select::Size::Xs;
        props.variant = select::Variant::Ghost;
        props.items = computed(move || {
            current.get().map_or_else(Vec::new, |value| {
                value
                    .targets
                    .iter()
                    .map(|target| SelectItem::new(target.kind.clone(), target.label.resolve()))
                    .collect()
            })
        })
        .into();
        props.value = computed(move || {
            select::Value::Controlled(current.get().map(|value| value.selected.clone().into()))
        })
        .into();
        props.disabled =
            computed(move || busy.get() || current.get().is_none_or(|value| !value.can_change))
                .into();
        row = row.child(select::select(props, move |kind| {
            let Some(value) = current
                .get_untracked()
                .filter(|value| value.can_change && !busy.get_untracked())
            else {
                return;
            };
            let Some(kind) = kind.filter(|kind| {
                value
                    .targets
                    .iter()
                    .any(|target| target.kind == kind.as_str())
            }) else {
                return;
            };
            if let Err(message) = client
                .get()
                .set_publishing(value.publishes, Some(kind.to_string()))
            {
                error.set(Some(message));
            }
        }));
    }
    row.child(crate::ui::switch::checkbox(
        "Create private repository",
        crate::ui::switch::ControlState {
            checked: computed(move || current.get().is_some_and(|value| value.publishes)).into(),
            disabled: computed(move || {
                busy.get() || current.get().is_none_or(|value| !value.can_change)
            })
            .into(),
            ..Default::default()
        },
        crate::ui::switch::Variant::Default,
        move |checked| {
            let Some(value) = current
                .get_untracked()
                .filter(|value| value.can_change && !busy.get_untracked())
            else {
                return;
            };
            if let Err(message) = client
                .get()
                .set_publishing(checked, Some(value.selected.clone()))
            {
                error.set(Some(message));
            }
        },
    ))
    .into_element()
}

pub fn command_palette_add_project(client: Rc<dyn AddProjectClient>) -> AnyElement {
    let open = signal(true);
    let nav = navigator();
    let origin = nav.top();
    let route = nav
        .stack
        .with_untracked(|stack| stack.iter().rev().nth(1).cloned());
    if let Some(route) = route {
        client.set_route(&route);
    }
    dialog(open, move |state| {
        let dismiss = origin.clone();
        state.on_open_change(move |next| {
            open.set(next);
            if !next && nav.top() == dismiss && dismiss == Route::AddProject {
                nav.back();
            }
        });
        let close: Rc<dyn Fn()> = Rc::new(move || {
            open.set(false);
            if nav.top() == origin && origin == Route::AddProject {
                nav.back();
            }
        });
        dialog_popup(
            state,
            PopupOptions {
                show_close_button: false,
                ..Default::default()
            },
            move || add_project_content(client.clone(), close.clone(), None),
        )
    })
    .into_element()
}

#[derive(Clone, Copy)]
pub(crate) struct AddProjectTasks(pub crate::runtime::tasks::TaskOwner);

pub(super) fn add_project_content(
    client: Rc<dyn AddProjectClient>,
    close: Rc<dyn Fn()>,
    return_to_palette: Option<Rc<dyn Fn()>>,
) -> AnyElement {
    use crate::runtime::tasks::TaskOwner;

    let owner = Owner::current();
    let form = TaskOwner::here();
    let retained = use_context::<AddProjectTasks>().map_or_else(TaskOwner::here, |tasks| tasks.0);
    let mounted = Rc::new(std::cell::Cell::new(true));
    let disposed = mounted.clone();
    cleanup(move || disposed.set(false));
    let mut changes = client.watch();
    let mut completed = client.completed();
    let mut publishing = client.publishing();
    let publication = signal(None::<Rc<PublishingView>>);
    crate::runtime::tasks::watch(async move {
        while let Some(value) = publishing.next().await {
            publication.set(value);
        }
    });
    let current = signal(None::<Rc<AddProjectView>>);
    crate::runtime::tasks::watch(async move {
        while let Some(next) = changes.next().await {
            current.set(Some(next));
        }
    });
    let client = stored(client);
    let is_palette = return_to_palette.is_some();
    let busy = signal(false);
    let error = signal(None::<Text>);
    let nav = navigator();
    let origin = nav.top();
    let completion_close = close.clone();
    let completion_origin = origin.clone();
    crate::runtime::tasks::watch(async move {
        if completed.next().await.is_some() && nav.top() == completion_origin {
            completion_close();
        }
    });
    let dismiss = close.clone();
    let submission_mounted = mounted.clone();
    let complete = Rc::new(move |result: Result<Option<Destination>, Text>| {
        if !mounted.get() {
            if let Err(message) = result {
                let Text::Key(message) = message else {
                    return;
                };
                if message.as_str() == t3_client::ClientError::DeliveryUnknown.to_string() {
                    crate::ui::toast::show_unknown_delivery();
                } else if message.as_str() == crate::ui::toast::SESSION_REFUSAL_NOTICE {
                    crate::ui::toast::show_session_refusal();
                }
            }
            return;
        }
        busy.set(false);
        match result {
            Ok(Some(destination)) if nav.top() == origin => {
                close();
                nav.open(destination.route());
            }
            Ok(_) => {}
            Err(message) => error.set(Some(message)),
        }
    });
    let finish_submission = {
        let complete = complete.clone();
        let mounted = submission_mounted.clone();
        Rc::new(move |result| match result {
            Ok(destination) => complete(Ok(destination)),
            Err(SubmitFailure::Inline(message)) => complete(Err(message)),
            Err(SubmitFailure::Cancelled) => {
                if mounted.get() {
                    busy.set(false);
                }
            }
            Err(SubmitFailure::Toast { title, message }) => {
                if mounted.get() {
                    busy.set(false);
                }
                toast_manager().add(stacked_thread_toast(ToastOptions {
                    variant: Variant::Error,
                    title,
                    description: Some(message),
                    ..Default::default()
                }));
            }
        })
    };
    let submit = {
        use futures::FutureExt;
        let finish = finish_submission.clone();
        Rc::new(move || {
            let Some(value) = current.get_untracked() else {
                return;
            };
            if busy.get_untracked() || !value.can_submit_in(is_palette) {
                return;
            }
            busy.set(true);
            error.set(None);
            let operation = if is_palette {
                client.get().submit_for_palette(value.revision)
            } else {
                client
                    .get()
                    .submit(value.revision)
                    .map(|result| result.map_err(SubmitFailure::Inline))
                    .boxed_local()
            };
            let finish = finish.clone();
            let tasks = if value.step == Step::Repository {
                form
            } else {
                retained
            };
            tasks.spawn(async move {
                finish(operation.await);
            });
        })
    };
    on_key_with(
        "escape",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| dismiss(),
    );
    let focused = signal(false);
    let highlighted = signal(None::<String>);
    let selectable = computed(move || {
        current.get().map_or_else(Vec::new, |value| {
            value
                .groups
                .iter()
                .flat_map(|group| &group.items)
                .filter(|item| !item.disabled)
                .map(|item| item.id.clone())
                .collect::<Vec<_>>()
        })
    });
    let selected = computed(move || {
        let value = current.get()?;
        selectable.with(|items| {
            highlighted
                .get()
                .filter(|id| items.contains(id))
                .or_else(|| {
                    matches!(value.step, Step::Environments | Step::Sources)
                        .then(|| items.first().cloned())
                        .flatten()
                })
        })
    });
    let select = {
        let complete = complete.clone();
        Rc::new(move |id: &str| {
            if busy.get_untracked() || !item_available(current.get_untracked().as_deref(), id) {
                return;
            }
            busy.set(true);
            error.set(None);
            let operation = client.get().select_item(id);
            let complete = complete.clone();
            owner.run(move || {
                crate::runtime::tasks::watch(async move {
                    complete(operation.await);
                })
            });
        })
    };
    let can_go_back = computed(move || current.get().is_some_and(|value| value.can_go_back));
    let has_parent = return_to_palette.is_some();
    let back = Rc::new(move || {
        if busy.get_untracked() {
            return;
        }
        if can_go_back.get_untracked() {
            highlighted.set(None);
            error.set(None);
            if let Err(message) = client.get().back() {
                error.set(Some(message));
            }
        } else if let Some(return_to_palette) = &return_to_palette {
            return_to_palette();
        }
    });
    let keys_back = back.clone();
    let keys_submit = submit.clone();
    effect(move || {
        if !focused.get() || busy.get() {
            return;
        }
        let focus = KeyOptions {
            when: When::Always,
            for_focus: true,
            ..Default::default()
        };
        for (key, forward) in [("down", true), ("up", false)] {
            on_key_with(key, focus, move |_| {
                selectable.with_untracked(|items| {
                    if items.is_empty() {
                        return;
                    }
                    let current = highlighted
                        .get_untracked()
                        .and_then(|current| items.iter().position(|id| *id == current));
                    let next = match (current, forward) {
                        (Some(index), true) => (index + 1) % items.len(),
                        (Some(index), false) => index.checked_sub(1).unwrap_or(items.len() - 1),
                        (None, true) => 0,
                        (None, false) => items.len() - 1,
                    };
                    highlighted.set(Some(items[next].clone()));
                });
            });
        }
        let Some(value) = current.get() else {
            return;
        };
        if value.query.is_empty() && (has_parent || value.can_go_back) {
            let back = keys_back.clone();
            on_key_with("backspace", focus, move |_| back());
        }
        if matches!(value.step, Step::LocalFolder | Step::CloneDestination) {
            on_key_with("tab", focus, move |_| {
                if let Err(message) = client.get().complete_path(highlighted.get_untracked()) {
                    error.set(Some(message));
                }
                highlighted.set(None);
            });
            let submit = keys_submit.clone();
            on_key_with("mod+enter", focus, move |_| submit());
        }
    });
    let input_submit = submit.clone();
    let button_submit = submit.clone();
    let input_select = select.clone();
    let file_manager_label = match nsh_core::element::os() {
        nsh_core::platform::Os::MacOs => Some(t("Open in Finder")),
        nsh_core::platform::Os::Windows => Some(t("Open in File Explorer")),
        nsh_core::platform::Os::Linux => Some(t("Open in Files")),
        _ => None,
    };
    let row_select = select;
    view().label(t("Command palette"))
                .app_class(tw("flex min-h-0 w-full flex-col overflow-hidden"))
                .child(view().app_class(tw("relative flex items-center gap-2 px-4 py-3"))
                    .child(dynamic(move || (has_parent || can_go_back.get()).then(|| {
                        let back = back.clone();
                        button(ButtonContent::Icon { icon: Icon::ArrowLeft, label: t("Back") }, ButtonVariant::Ghost, ButtonSize::IconSm,
                            move || busy.get(), move || back())
                    })))
                    .child(view().app_class(tw("min-w-0 flex-1"))
                        .child(crate::ui::input::editable_input().auto_focus(true)
                            .on_focus(move || focused.set(true)).on_blur(move || focused.set(false))
                            .label(t("Command palette"))
                            .disabled(move || busy.get())
                            .value(move || current.get().map_or_else(String::new, |value| value.query.clone()))
                            .placeholder(move || current.get().map_or_else(String::new, |value| value.placeholder.resolve().to_string()))
                            .on_change(move |query: &str| {
                                if !busy.get_untracked() {
                                    highlighted.set(None);
                                    error.set(None);
                                    if let Err(message) = client.get().set_query(query.into()) { error.set(Some(message)); }
                                }
                            })
                            .on_submit(move |_: &str| {
                                if let Some(id) = selected.get_untracked() { input_select(&id); }
                                else { input_submit(); }
                            })
                            .submit_behavior(SubmitBehavior::Submit)
                            .text_color(move || palette().foreground)
                            .app_class(tw("w-full bg-transparent text-base sm:text-sm outline-none"))))
                    .child(dynamic(move || {
                        let submit = button_submit.clone();
                        current.get().filter(|value| matches!(value.step, Step::LocalFolder | Step::NewProject | Step::Repository | Step::CloneDestination)).map(|value| {
                            command_palette_submit_button(value.submit_label.clone(), value.submit_accessibility.clone(),
                                move || busy.get() || current.get().is_none_or(|value| !value.can_submit_in(is_palette)), move || submit())
                        })
                    })))
                .child(dynamic(move || current.get().and_then(|value| value.summary.clone()).map(|summary| match summary {
                    Summary::New { name, path, root, environment } => new_project_summary(&name, &path, &root, environment.as_deref()),
                    Summary::Repository { title, url, icon } => remote_repository_summary(&title, &url, icon),
                })))
                .child(dynamic(move || publication.get().map(|_| new_project_publication(publication,client,busy,error))))
                .child(dynamic(move || {
                    let value = current.get();
                    let message = error.get().or_else(|| value.as_ref().and_then(|value| value.error.clone()));
                    message.map(|message| text(message.resolve()).role(AccessibilityRole::Alert)
                        .app_class(tw("px-4 py-3 text-sm text-muted-foreground")))
                }))
                .child(dynamic(move || current.get().filter(|value| value.loading_folders).map(|_| {
                    text(t("Loading folders...")).app_class(tw("px-4 py-3 text-sm text-muted-foreground"))
                })))
                .child(scroll().app_class(tw("min-h-0 max-h-80"))
                    .child(dynamic(move || {
                        let mut groups = view().app_class(tw("px-2 py-2"));
                        let Some(value) = current.get() else { return groups; };
                        for group in value.groups.iter().filter(|group| !group.items.is_empty()) {
                            groups = groups.child(text(group.label.resolve()).app_class(tw("px-2 py-1.5 font-medium text-muted-foreground text-xs")));
                            for item in &group.items {
                                let id = item.id.clone();
                                let choose = row_select.clone();
                                let id_for_disabled = id.clone();
                                let id_for_highlight = id.clone();
                                let row = nsh_base::button().accessibility_label(Some(item.title.resolve()))
                                    .disabled(move || busy.get() || !item_available(current.get().as_deref(), &id_for_disabled))
                                    .on_press(move || choose(&id))
                                    .app_class(move || tw(&cn([
                                        Some("flex min-h-8 cursor-default select-none items-center gap-2 rounded-sm px-2 py-1 text-base outline-none hover:bg-accent disabled:opacity-64 sm:min-h-7 sm:text-sm"),
                                        selected.with(|selected| selected.as_ref() == Some(&id_for_highlight)).then_some("bg-accent"),
                                    ])))
                                    .child(view().app_class(tw("flex h-5 shrink-0 items-center self-start pt-0.5"))
                                        .child(icon(item.icon, 16.0, || palette().muted_foreground)))
                                    .child(view().app_class(tw("flex min-w-0 flex-1 flex-col"))
                                        .child(text(item.title.resolve()).app_class(tw("flex min-w-0 items-center gap-1.5 text-sm text-foreground")))
                                        .children(item.description.clone().map(|description| text(description.resolve()).app_class(tw("min-w-0 text-muted-foreground/70 text-xs")))));
                                groups = groups.child(row);
                            }
                        }
                        if value.groups.iter().all(|group| group.items.is_empty()) && let Some(message) = &value.empty_message {
                            groups = groups.child(text(message.resolve()).app_class(tw("py-10 text-center text-sm text-muted-foreground")));
                        }
                        groups
                    })))
                .child(dynamic(move || {
                    let finish = finish_submission.clone();
                    let label = file_manager_label.clone()?;
                    current.get().filter(|value| value.folder_picker_label.is_some()).map(|_| {
                        button(ButtonContent::Label(label), ButtonVariant::GhostMuted, ButtonSize::Xs,
                            move || busy.get() || current.get().is_none_or(|value| !value.can_pick_folder), move || {
                                let Some(value) = current.get_untracked().filter(|value| value.can_pick_folder) else { return; };
                                if busy.get_untracked() { return; }
                                busy.set(true);
                                error.set(None);
                                let mut dialog = nsh_core::file_dialog::OpenDialog::folders();
                                let proposed = std::path::Path::new(&value.query);
                                if proposed.is_absolute() {
                                    let directory = if value.query.ends_with(['/', '\\']) { Some(proposed) } else { proposed.parent() };
                                    if let Some(directory) = directory {
                                        dialog = dialog.directory(directory);
                                    }
                                }
                                let picked = nsh_core::element::pick_paths(dialog);
                                let finish = finish.clone();
                                form.spawn(async move {
                                    let Ok(Some(paths)) = picked.await else {
                                        busy.set(false);
                                        return;
                                    };
                                    let Some(path) = paths.first() else {
                                        busy.set(false);
                                        return;
                                    };
                                    let operation = client.get().submit_picked_folder(value.revision, path.to_string_lossy().into_owned());
                                    retained.spawn(async move { finish(operation.await); });
                                });
                            })
                    })
                })).into_element()
}

fn item_available(value: Option<&AddProjectView>, id: &str) -> bool {
    value.is_some_and(|value| {
        value
            .groups
            .iter()
            .flat_map(|group| &group.items)
            .any(|item| item.id == id && !item.disabled)
    })
}

/// Port of CommandPaletteAddProject.tsx CommandPaletteSubmitButton.
fn command_palette_submit_button(
    label: Text,
    aria_label: Text,
    disabled: impl Fn() -> bool + 'static,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    // Button has no child/keycap slot; the Enter keycap awaits the UI-BUTTON content seam.
    let _ = aria_label;
    button(
        ButtonContent::Label(label.resolve().to_string()),
        ButtonVariant::Outline,
        ButtonSize::Xs,
        disabled,
        submit,
    )
}

/// Port of CommandPaletteAddProject.tsx NewProjectSummary.
fn new_project_summary(
    name: &str,
    path: &str,
    root: &str,
    environment: Option<&str>,
) -> AnyElement {
    let title = if name.is_empty() {
        Text::from("New project")
    } else {
        Text::content(name.to_owned())
    };
    let description = match (name.is_empty(), environment) {
        (false, None) => tr("Creates {path}", &[("path", Value::from(path))]),
        (false, Some(environment)) => tr(
            "Creates {path} on {environment}",
            &[
                ("path", Value::from(path)),
                ("environment", Value::from(environment)),
            ],
        ),
        (true, None) => tr("Goes in {path}", &[("path", Value::from(root))]),
        (true, Some(environment)) => tr(
            "Goes in {path} on {environment}",
            &[
                ("path", Value::from(root)),
                ("environment", Value::from(environment)),
            ],
        ),
    };
    view()
        .app_class(tw("p-2 pb-0"))
        .child(summary_row(
            title,
            Text::content(description),
            Icon::FolderGit2,
        ))
        .into_element()
}

/// Port of CommandPaletteAddProject.tsx RemoteRepositorySummary.
fn remote_repository_summary(title: &str, url: &str, glyph: Icon) -> AnyElement {
    view()
        .app_class(tw("shrink-0 p-2 pb-0"))
        .child(
            text(t("Repository"))
                .app_class(tw("px-2 py-1.5 font-medium text-muted-foreground text-xs")),
        )
        .child(summary_row(
            Text::content(title.to_owned()),
            Text::content(url.to_owned()),
            glyph,
        ))
        .into_element()
}

fn summary_row(title: Text, description: Text, glyph: Icon) -> AnyElement {
    view()
        .app_class(tw("flex min-h-8 items-center gap-2 rounded-sm px-2 py-1.5"))
        .child(
            view()
                .app_class(tw("flex h-5 shrink-0 items-center self-start pt-0.5"))
                .child(icon(glyph, 16.0, || palette().muted_foreground)),
        )
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-1 flex-col"))
                .child(text(title.resolve()).app_class(tw("truncate text-foreground text-sm")))
                .child(
                    text(description.resolve())
                        .app_class(tw("truncate text-muted-foreground/85 text-xs")),
                ),
        )
        .into_element()
}
