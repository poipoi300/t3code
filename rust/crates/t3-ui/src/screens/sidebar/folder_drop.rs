//! OS folder and file drops. NSH delivers them to the nearest registered element.

use std::rc::Rc;

use futures::lock::Mutex;
use nsh_core::{element::FileDropEvent, prelude::*};
use t3_client::{
    types::ThreadKey,
    view_logic::shell::sidebar::chrome::{DropNotice, folder_drop_notice},
};

use super::row::RowThreadActions;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use super::selection;
use crate::{
    i18n::Text,
    runtime::tasks::TaskOwner,
    state::nav::Navigator,
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        toast::{ToastOptions, Variant, stacked_thread_toast, toast_manager},
    },
};

#[derive(Clone, Copy)]
pub(super) struct DropZone {
    client: Stored<Option<Rc<dyn RowThreadActions>>>,
    tasks: TaskOwner,
    queue: Stored<Rc<Mutex<()>>>,
    active: Signal<bool>,
}

impl DropZone {
    pub(super) fn new(client: Option<Rc<dyn RowThreadActions>>, tasks: TaskOwner) -> Self {
        Self {
            client: stored(client),
            tasks,
            queue: stored(Rc::new(Mutex::new(()))),
            active: signal(false),
        }
    }

    pub(super) fn hide(self) {
        self.active.set(false);
    }

    pub(super) fn area(self, content: impl IntoElement, nav: Navigator) -> impl IntoElement {
        let desktop = crate::host::native_desktop();
        view()
            .test_id("sidebar-folder-drop")
            .app_class(tw("relative flex h-full w-full min-h-0 flex-1 flex-col"))
            .on_file_drag_enter(move || self.active.set(true))
            .on_file_drag_leave(move || self.hide())
            .on_file_drop(move |event: &FileDropEvent| self.accept(&event.uris, None, nav))
            .child(content)
            .child(when(move || self.active.get(), move || {
                let label = if desktop {
                    "Drop folders to add projects"
                } else {
                    DropNotice::DesktopOnly.copy().0
                };
                view()
                    .accessible(false)
                    .app_class(tw("pointer-events-none absolute inset-1.5 z-30 flex flex-col items-center justify-center gap-2 rounded-lg bg-sidebar/90 px-4 text-center text-sm text-sidebar-foreground ring-1 ring-inset ring-primary/70"))
                    .child(icon_with_class(Icon::FolderPlus, "size-5 text-sidebar-muted-foreground"))
                    .child(text(crate::i18n::t(label)))
            }))
    }

    pub(super) fn accept(self, uris: &[String], target: Option<ThreadKey>, nav: Navigator) {
        self.hide();
        if uris.is_empty() {
            return;
        }
        let desktop = crate::host::native_desktop();
        if let Some(notice) = folder_drop_notice(desktop, true) {
            show_notice(notice);
            return;
        }

        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            use t3_client::ClientError;

            let uris = uris.to_vec();
            let queue = self.queue.get();
            let client = self.client.get();
            let selection = use_context::<selection::Interactions>();
            self.tasks.spawn(async move {
                let _pending = queue.lock().await;
                let Ok(dropped) =
                    blocking(move || t3_platform::drop_paths::classify_local_drop(&uris)).await
                else {
                    return;
                };
                if !dropped.files.is_empty() {
                    if let Some((key, client)) = target.zip(client.as_ref()) {
                        let result = client.stage_sidebar_files(key.clone(), dropped.files).await;
                        // Intake can stage part of a drop before reporting a rejected file.
                        if !matches!(&result, Err(ClientError::Cancelled))
                            && nav.top().thread() != Some(&key)
                        {
                            if let Some(selection) = selection {
                                selection.store.clear_selection();
                                selection.store.set_anchor(&selection::row_key(&key));
                            }
                            nav.open(crate::state::nav::Route::Thread(key));
                        }
                    } else {
                        show_notice(DropNotice::FilesNeedThread);
                    }
                }
                let folders: Vec<_> = dropped
                    .folders
                    .into_iter()
                    .filter_map(|folder| match folder.path {
                        Some(path) => Some((path, folder.name)),
                        None => {
                            show_folder_failure(
                                folder.name,
                                Text::from("T3 Code could not read the folder's path."),
                            );
                            None
                        }
                    })
                    .collect();
                if folders.is_empty() {
                    return;
                }
                let Some(client) = client else {
                    show_notice(DropNotice::LocalDisconnected);
                    return;
                };
                let local = client.desktop_drop_environment().await;
                let Some(local) = local.filter(|local| client.desktop_drop_ready(local)) else {
                    show_notice(DropNotice::LocalDisconnected);
                    return;
                };
                for (path, name) in folders {
                    let (route, notices) = client
                        .add_dropped_folder(
                            local.clone(),
                            path,
                            t3_platform::drop_paths::operating_system(),
                        )
                        .await;
                    for notice in notices {
                        toast_manager().add(stacked_thread_toast(ToastOptions {
                            variant: Variant::Error,
                            title: Text::client_key(notice.title),
                            description: Some(Text::content(notice.description)),
                            ..Default::default()
                        }));
                    }
                    match route {
                        Ok(route) => nav.open(route),
                        Err(ClientError::Disconnected | ClientError::SessionChanged) => {
                            show_notice(DropNotice::LocalDisconnected);
                            break;
                        }
                        Err(error) => show_folder_failure(name, Text::content(error.to_string())),
                    }
                }
            });
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let _ = (self.client, self.tasks, self.queue, target, nav);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn show_folder_failure(name: String, description: Text) {
    use crate::i18n::{Value, tr};

    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: Variant::Error,
        title: Text::content(tr(
            "Could not add \"{folder}\"",
            &[("folder", Value::Text(name))],
        )),
        description: Some(description),
        ..Default::default()
    }));
}

fn show_notice(notice: DropNotice) {
    let (title, description) = notice.copy();
    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: if notice == DropNotice::LocalDisconnected {
            Variant::Error
        } else {
            Variant::Info
        },
        title: Text::from(title),
        description: Some(Text::from(description)),
        ..Default::default()
    }));
}

#[cfg(all(test, target_os = "linux"))]
#[path = "folder_drop_tests.rs"]
mod tests;
