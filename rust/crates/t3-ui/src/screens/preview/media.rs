//! `MediaActions.tsx`: the context menu of an image or video (secondary click, the menu key or a
//! held finger). The actions and what they copy are `t3_client::preview::media_actions`.
use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::preview::media_actions::{
    MediaAction, MediaSource, clipboard_text, media_menu, tooltip,
};

use crate::{
    i18n::t,
    ui::{
        menu::{ItemOptions, MenuOptions, context_menu, menu_item, menu_item_label, menu_popup},
        toast::{ToastOptions, Variant, toast_manager},
    },
};

/// What the host lets the menu do with the media itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaHost {
    /// This connection may read host files (`AuthFilesystemReadScope`).
    pub can_read: bool,
    /// The host can download the media.
    pub can_save: bool,
    /// The host can put an image on the clipboard.
    pub can_copy_image: bool,
}

/// Wraps `child` (the image or video) with the media menu.
pub fn media_actions(
    source: MediaSource,
    host: MediaHost,
    on_open_file: Option<Rc<dyn Fn()>>,
    child: impl IntoElement,
) -> impl IntoElement {
    let reference = source.reference.clone();
    let items = media_menu(&source, host.can_read, host.can_save, host.can_copy_image);
    let rows: Vec<AnyElement> = items
        .into_iter()
        .map(|item| {
            let reference = reference.clone();
            let on_open_file = on_open_file.clone();
            let label = t(item.label);
            menu_item(
                label.clone(),
                ItemOptions {
                    disabled: item.disabled.into(),
                    ..Default::default()
                },
                menu_item_label(label),
                move || match item.action {
                    MediaAction::OpenFile => {
                        if let Some(open) = &on_open_file {
                            open();
                        }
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
    context_menu(
        view()
            .label(SharedString::from(label))
            .focusable(true)
            .child(child),
        MenuOptions::default(),
        || false,
        menu_popup(view().children(rows)),
    )
}
