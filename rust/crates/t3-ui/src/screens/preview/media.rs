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

/// What the host lets the menu do with the media itself. Saving and copying the image need the
/// asset URL and a binary clipboard, which the client does not have yet, so those two items are
/// always shown disabled rather than offered and then doing nothing.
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
    let items = media_menu(&source, host.can_read, false, false);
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
