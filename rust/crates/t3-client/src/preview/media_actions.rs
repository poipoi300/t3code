//! The media context menu (`MediaActions.tsx`, `packages/client-runtime/src/mediaActions.ts`).
//!
//! Which actions an image or video offers, and what a copy action puts on the clipboard. Saving
//! and copying the image itself need the asset URL and a binary clipboard; they are offered
//! disabled until the host provides both.
use crate::workspace::project_ops::paths::is_windows_absolute_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

/// Where the media came from (`MediaReference`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaReference {
    File {
        path: String,
        relative_path: Option<String>,
    },
    Url(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaSource {
    pub kind: MediaKind,
    pub name: String,
    pub src: Option<String>,
    pub reference: Option<MediaReference>,
    /// The file viewer can open it.
    pub can_open_file: bool,
}

/// `MediaActionId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaAction {
    CopyFullPath,
    CopyRelativePath,
    CopyUrl,
    OpenFile,
    Save,
    CopyImage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaMenuItem {
    pub action: MediaAction,
    /// English text, translated where it is shown.
    pub label: &'static str,
    pub disabled: bool,
}

/// `formatFilePathForClipboard`: a Windows host's path uses backslashes.
pub fn format_file_path_for_clipboard(path: &str, host_path: &str) -> String {
    if is_windows_absolute_path(host_path) {
        path.replace('/', "\\")
    } else {
        path.to_owned()
    }
}

/// The menu `showMenu` builds. `can_read` is whether this connection may read host files;
/// `can_save` and `can_copy_image` whether the host can download media and put an image on the
/// clipboard.
pub fn media_menu(
    source: &MediaSource,
    can_read: bool,
    can_save: bool,
    can_copy_image: bool,
) -> Vec<MediaMenuItem> {
    let unavailable = !can_read || source.src.is_none();
    let item = |action, label, disabled| MediaMenuItem {
        action,
        label,
        disabled,
    };
    let mut items = Vec::new();
    match &source.reference {
        Some(MediaReference::File { relative_path, .. }) => {
            items.push(item(MediaAction::CopyFullPath, "Copy full path", false));
            if relative_path
                .as_deref()
                .is_some_and(|path| !path.is_empty())
            {
                items.push(item(
                    MediaAction::CopyRelativePath,
                    "Copy relative path",
                    false,
                ));
            }
        }
        Some(MediaReference::Url(_)) => items.push(item(MediaAction::CopyUrl, "Copy URL", false)),
        None => {}
    }
    if source.can_open_file {
        items.push(item(
            MediaAction::OpenFile,
            "Open in file viewer",
            !can_read,
        ));
    }
    let save = match source.kind {
        MediaKind::Image => "Save image",
        MediaKind::Video => "Save video",
    };
    items.push(item(MediaAction::Save, save, unavailable || !can_save));
    if source.kind == MediaKind::Image {
        items.push(item(
            MediaAction::CopyImage,
            "Copy image",
            unavailable || !can_copy_image,
        ));
    }
    items
}

/// The text a copy action writes, with the toast title for it.
pub fn clipboard_text(
    action: MediaAction,
    reference: Option<&MediaReference>,
) -> Option<(String, &'static str)> {
    match (action, reference) {
        (MediaAction::CopyFullPath, Some(MediaReference::File { path, .. })) => {
            Some((format_file_path_for_clipboard(path, path), "Path copied"))
        }
        (
            MediaAction::CopyRelativePath,
            Some(MediaReference::File {
                path,
                relative_path: Some(relative),
            }),
        ) => Some((
            format_file_path_for_clipboard(relative, path),
            "Path copied",
        )),
        (MediaAction::CopyUrl, Some(MediaReference::Url(url))) => Some((url.clone(), "URL copied")),
        _ => None,
    }
}

/// The tooltip: the file's path or the URL.
pub fn tooltip(source: &MediaSource) -> Option<String> {
    match &source.reference {
        Some(MediaReference::File { path, .. }) => Some(path.clone()),
        Some(MediaReference::Url(url)) => Some(url.clone()),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(reference: Option<MediaReference>) -> MediaSource {
        MediaSource {
            kind: MediaKind::Image,
            name: "shot.png".into(),
            src: Some("data:image/png;base64,AA==".into()),
            reference,
            can_open_file: true,
        }
    }

    fn actions(items: &[MediaMenuItem]) -> Vec<(MediaAction, bool)> {
        items
            .iter()
            .map(|item| (item.action, item.disabled))
            .collect()
    }

    #[test]
    fn a_file_image_offers_both_paths_open_save_and_copy() {
        let source = image(Some(MediaReference::File {
            path: "/repo/shots/a.png".into(),
            relative_path: Some("shots/a.png".into()),
        }));
        assert_eq!(
            actions(&media_menu(&source, true, true, true)),
            vec![
                (MediaAction::CopyFullPath, false),
                (MediaAction::CopyRelativePath, false),
                (MediaAction::OpenFile, false),
                (MediaAction::Save, false),
                (MediaAction::CopyImage, false),
            ]
        );
    }

    #[test]
    fn unreadable_or_missing_media_disables_what_needs_its_bytes() {
        let mut source = image(Some(MediaReference::Url("https://a.example/x.png".into())));
        assert_eq!(
            actions(&media_menu(&source, false, true, true)),
            vec![
                (MediaAction::CopyUrl, false),
                (MediaAction::OpenFile, true),
                (MediaAction::Save, true),
                (MediaAction::CopyImage, true),
            ]
        );
        source.src = None;
        source.kind = MediaKind::Video;
        source.can_open_file = false;
        let items = media_menu(&source, true, true, true);
        assert_eq!(
            actions(&items),
            vec![(MediaAction::CopyUrl, false), (MediaAction::Save, true)]
        );
        assert_eq!(items[1].label, "Save video");
    }

    #[test]
    fn copied_paths_use_the_hosts_separator() {
        let windows = MediaReference::File {
            path: "C:/repo/a.png".into(),
            relative_path: Some("shots/a.png".into()),
        };
        assert_eq!(
            clipboard_text(MediaAction::CopyFullPath, Some(&windows)),
            Some(("C:\\repo\\a.png".into(), "Path copied"))
        );
        assert_eq!(
            clipboard_text(MediaAction::CopyRelativePath, Some(&windows)),
            Some(("shots\\a.png".into(), "Path copied"))
        );
        let url = MediaReference::Url("https://a.example/x.png".into());
        assert_eq!(
            clipboard_text(MediaAction::CopyUrl, Some(&url)),
            Some(("https://a.example/x.png".into(), "URL copied"))
        );
        assert_eq!(clipboard_text(MediaAction::CopyUrl, Some(&windows)), None);
    }
}
