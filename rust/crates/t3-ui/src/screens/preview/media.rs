//! `MediaActions.tsx`: the context menu of an image or video (secondary click, the menu key or a
//! held finger). The actions and what they copy are `t3_client::preview::media_actions`; the
//! bytes Save and Copy image read are `t3_client::preview::media_bytes`.
//!
//! Save asks where with the native save dialog (the only source of the path) and writes off the
//! UI thread (`crate::runtime::save`). Copy image puts a bounded PNG on the clipboard
//! (`clipboard_png`). Rust only: while one of a menu's actions runs, its Save and Copy image are
//! disabled (TS opens no second menu until the action ends).
use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::preview::{
    media_actions::{
        MediaAction, MediaSource, clipboard_text, media_file_name, media_menu, tooltip,
    },
    media_bytes::{MAX_COPIED_IMAGE_BYTES, MAX_SAVED_MEDIA_BYTES, MediaRead, media_read},
};

use crate::{
    i18n::t,
    runtime::tasks::TaskOwner,
    ui::{
        menu::{ItemOptions, MenuOptions, context_menu, menu_item, menu_item_label, menu_popup},
        toast::{ToastId, ToastOptions, Variant, stacked_thread_toast, toast_manager},
    },
};

/// What the host lets the menu do with the media itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaHost {
    /// This connection may read host files (`AuthFilesystemReadScope`).
    pub can_read: bool,
}

/// `useMediaActions`' `canReadMedia`: media served from host files needs this connection's
/// `filesystem:read` grant; anything else (a web URL, an attachment) is readable.
pub fn media_host(environment: Option<&t3_client::types::EnvironmentId>) -> MediaHost {
    MediaHost {
        can_read: environment.is_none_or(|environment| {
            crate::screens::panel::files_tree::files_runtime()
                .is_some_and(|files| files.0.read_access(environment).allowed)
        }),
    }
}

/// Wraps `child` (the image or video) with the media menu.
pub fn media_actions(
    source: MediaSource,
    host: MediaHost,
    on_open_file: Option<Rc<dyn Fn()>>,
    child: impl IntoElement,
) -> impl IntoElement {
    menu_around(source, host, on_open_file, child, None)
}

/// [`media_actions`] for a preview that fills its panel (the file viewer's image or video).
pub fn media_actions_filling(
    source: MediaSource,
    host: MediaHost,
    child: impl IntoElement,
) -> impl IntoElement {
    menu_around(
        source,
        host,
        None,
        child,
        Some("flex min-h-0 min-w-0 flex-1 flex-col"),
    )
}

fn menu_around(
    source: MediaSource,
    host: MediaHost,
    on_open_file: Option<Rc<dyn Fn()>>,
    child: impl IntoElement,
    class: Option<&'static str>,
) -> impl IntoElement {
    let reference = source.reference.clone();
    let owner = TaskOwner::here();
    let busy = signal(false);
    let items = media_menu(
        &source,
        host.can_read,
        crate::runtime::save::saves_supported(),
        copies_images(),
    );
    let rows: Vec<AnyElement> = items
        .into_iter()
        .map(|item| {
            let reference = reference.clone();
            let on_open_file = on_open_file.clone();
            let source = source.clone();
            let label = t(item.label);
            let needs_bytes = matches!(item.action, MediaAction::Save | MediaAction::CopyImage);
            let disabled = item.disabled;
            menu_item(
                label.clone(),
                ItemOptions {
                    disabled: Prop::bind(move || disabled || (needs_bytes && busy.get())),
                    ..Default::default()
                },
                menu_item_label(label),
                move || match item.action {
                    MediaAction::OpenFile => {
                        if let Some(open) = &on_open_file {
                            open();
                        }
                    }
                    MediaAction::Save | MediaAction::CopyImage => {
                        if disabled || busy.get_untracked() {
                            return;
                        }
                        busy.set(true);
                        let source = source.clone();
                        let action = item.action;
                        owner.spawn(async move {
                            media_action(action, source).await;
                            let _ = busy.try_set(false);
                        });
                    }
                    action => {
                        if let Some((text, title)) = clipboard_text(action, reference.as_ref()) {
                            set_clipboard(text);
                            toast_manager().add(ToastOptions {
                                variant: Variant::Success,
                                title: t(title).into(),
                                ..Default::default()
                            });
                        }
                    }
                },
            )
            .into_element()
        })
        .collect();
    let label = tooltip(&source).unwrap_or_else(|| source.name.clone());
    let trigger = view()
        .label(SharedString::from(label))
        .focusable(true)
        .child(child);
    let trigger = match class {
        Some(class) => trigger.app_class(crate::theme::tw(class)),
        None => trigger,
    };
    context_menu(
        trigger,
        MenuOptions::default(),
        || false,
        menu_popup(view().children(rows)),
    )
}

/// Whether this platform puts images on the clipboard (NSH: every backend but Android's).
fn copies_images() -> bool {
    cfg!(not(target_os = "android"))
}

/// The progress toast of one action: closed if the action is dropped before it says how it ended
/// (its row left the timeline), so no "Preparing…" toast is left spinning.
struct Progress(Option<ToastId>);

impl Progress {
    fn show(title: String) -> Self {
        Self(Some(toast_manager().add(ToastOptions {
            variant: Variant::Loading,
            title: title.into(),
            timeout: None,
            ..Default::default()
        })))
    }

    fn end(mut self, options: Option<ToastOptions>) {
        let Some(id) = self.0.take() else { return };
        match options {
            Some(options) => {
                toast_manager().update(id, options);
            }
            None => {
                toast_manager().close(id);
            }
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            toast_manager().close(id);
        }
    }
}

/// TS `showMenu` for Save and Copy image: a progress toast, the action, then its success or its
/// error (`Could not save image`, with what failed).
async fn media_action(action: MediaAction, source: MediaSource) {
    let noun = match source.kind {
        t3_client::preview::media_actions::MediaKind::Image => "image",
        t3_client::preview::media_actions::MediaKind::Video => "video",
    };
    let (progress, done, failure) = match action {
        MediaAction::Save => (
            format!("Preparing {noun} download…"),
            "Download started",
            format!("Could not save {noun}"),
        ),
        _ => (
            "Copying image…".to_owned(),
            "Image copied",
            "Could not copy image".to_owned(),
        ),
    };
    let progress = Progress::show(t(&progress));
    let outcome = match action {
        MediaAction::Save => save_media(&source).await,
        _ => copy_image(&source).await.map(|()| true),
    };
    let toast = match outcome {
        Ok(true) => Some(ToastOptions {
            variant: Variant::Success,
            title: t(done).into(),
            ..Default::default()
        }),
        // The reader closed the save dialog: nothing to say.
        Ok(false) => None,
        Err(message) => Some(stacked_thread_toast(ToastOptions {
            variant: Variant::Error,
            title: t(&failure).into(),
            description: Some(crate::i18n::Text::content(message)),
            ..Default::default()
        })),
    };
    progress.end(toast);
}

/// The media's bytes, at most `limit`: an inline source is decoded here, anything else is read
/// through the client (`ProjectFiles::media_bytes`).
async fn read_media(source: &MediaSource, limit: usize) -> Result<Vec<u8>, String> {
    let read = media_read(source).map_err(str::to_owned)?;
    if let MediaRead::Inline(src) = &read {
        return t3_client::preview::media_bytes::data_url_bytes(src, limit).map_err(str::to_owned);
    }
    let files = crate::screens::panel::files_tree::files_runtime()
        .ok_or_else(|| t3_client::preview::media_bytes::UNAVAILABLE.to_owned())?;
    files.0.media_bytes(read, limit).await
}

/// TS `save`: the media's bytes, saved where the reader says. `Ok(false)` when they said nowhere.
async fn save_media(source: &MediaSource) -> Result<bool, String> {
    use crate::runtime::save::SaveOutcome;
    let bytes = read_media(source, MAX_SAVED_MEDIA_BYTES).await?;
    let suggested = t3_client::mcp_apps::downloads::safe_file_name(&media_file_name(source));
    #[cfg(not(target_arch = "wasm32"))]
    let write = t3_client::mcp_apps::downloads::write_new_file;
    // The web has no file system: `save_bytes` refuses before anything would be written.
    #[cfg(target_arch = "wasm32")]
    let write = |_: &std::path::Path, _: &[u8]| -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    };
    match crate::runtime::save::save_bytes(suggested, bytes, write).await {
        SaveOutcome::Saved => Ok(true),
        SaveOutcome::Declined => Ok(false),
        SaveOutcome::Unasked(error) | SaveOutcome::Failed(error) => Err(error),
    }
}

/// TS `copyImage`: the image as a bounded PNG on the clipboard. The conversion runs off the UI
/// thread where there is one.
async fn copy_image(source: &MediaSource) -> Result<(), String> {
    let bytes = read_media(source, MAX_COPIED_IMAGE_BYTES).await?;
    let convert =
        move || crate::screens::panel::file_formats::clipboard_png(&bytes, MAX_COPIED_IMAGE_BYTES);
    #[cfg(not(target_arch = "wasm32"))]
    let png = blocking(convert)
        .await
        .map_err(|_| crate::screens::panel::file_formats::COPY_UNDECODABLE)?;
    #[cfg(target_arch = "wasm32")]
    let png = convert();
    let png = png.map_err(t)?;
    set_clipboard_image(
        t3_client::workspace::project_files::assets::preview_data_url("image/png", &png),
    );
    Ok(())
}
