//! The media context menu (`MediaActions.tsx`, `packages/client-runtime/src/mediaActions.ts`).
//!
//! Which actions an image or video offers, and what a copy action puts on the clipboard. Saving
//! and copying the image itself read its bytes (`super::media_bytes`); a host that cannot save
//! or put an image on the clipboard offers them disabled.
use crate::workspace::project_ops::paths::is_windows_absolute_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

/// Where the media came from (`mediaReference.ts`). Built only by [`MediaReference::file`] and
/// [`MediaReference::url`], so a copied relative path never climbs out of the workspace and a
/// copied URL is never `javascript:` or `file:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaReference(Reference);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Reference {
    File {
        path: String,
        relative_path: Option<String>,
    },
    Url(String),
}

/// `absolutePathParts`: the root and the `.`/`..`-resolved segments of an absolute path. A
/// Windows path (a drive, `\\server`, or `//server`, which Windows reads the same) has a
/// lower-cased root; its segments compare without case.
struct PathParts {
    root: String,
    segments: Vec<String>,
    windows: bool,
}

fn absolute_path_parts(path: &str) -> Option<PathParts> {
    let windows = is_windows_absolute_path(path) || path.starts_with("//");
    let normalized = if windows {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    let prefix_len = if windows {
        windows_prefix_len(&normalized)?
    } else if normalized.starts_with('/') {
        1
    } else {
        return None;
    };
    let mut segments: Vec<String> = Vec::new();
    for segment in normalized[prefix_len..].split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_owned()),
        }
    }
    let prefix = &normalized[..prefix_len];
    let root = prefix.strip_suffix('/').unwrap_or(prefix);
    Some(PathParts {
        root: if windows {
            root.to_lowercase()
        } else {
            root.to_owned()
        },
        segments,
        windows,
    })
}

/// `/^(?:[a-z]:\/|\/\/[^/]+\/[^/]+(?:\/|$))/i`: a drive and its slash, or `//server/share`
/// with the slash after it when there is one.
fn windows_prefix_len(normalized: &str) -> Option<usize> {
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return Some(3);
    }
    let rest = normalized.strip_prefix("//")?;
    let (server, after) = rest.split_once('/')?;
    if server.is_empty() {
        return None;
    }
    let share_len = after.find('/').unwrap_or(after.len());
    if share_len == 0 {
        return None;
    }
    let end = 2 + server.len() + 1 + share_len;
    Some(if normalized[end..].starts_with('/') {
        end + 1
    } else {
        end
    })
}

impl MediaReference {
    /// `mediaFileReference`: `path` as given; a relative path only when it lies inside
    /// `workspace_root` once `.` and `..` are resolved, on the same kind of path and root.
    pub fn file(path: &str, workspace_root: Option<&str>) -> Self {
        let relative_path =
            absolute_path_parts(path)
                .zip(workspace_root.and_then(absolute_path_parts))
                .filter(|(target, workspace)| {
                    target.windows == workspace.windows
                        && target.root == workspace.root
                        && target.segments.len() > workspace.segments.len()
                        && workspace.segments.iter().zip(&target.segments).all(
                            |(segment, other)| {
                                if workspace.windows {
                                    segment.to_lowercase() == other.to_lowercase()
                                } else {
                                    segment == other
                                }
                            },
                        )
                })
                .map(|(target, workspace)| target.segments[workspace.segments.len()..].join("/"));
        Self(Reference::File {
            path: path.to_owned(),
            relative_path,
        })
    }

    /// `mediaUrlReference`: an `http`, `https` or protocol-relative URL, as authored; anything
    /// else (`javascript:`, `file:`, `data:`) is not a reference.
    pub fn url(url: &str) -> Option<Self> {
        let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://") || url.starts_with("//"))
        {
            return None;
        }
        let absolute = if url.starts_with("//") {
            format!("https:{url}")
        } else {
            url.to_owned()
        };
        let parsed = url::Url::parse(&absolute).ok()?;
        matches!(parsed.scheme(), "http" | "https").then(|| Self(Reference::Url(url.to_owned())))
    }

    pub fn path(&self) -> Option<&str> {
        match &self.0 {
            Reference::File { path, .. } => Some(path),
            Reference::Url(_) => None,
        }
    }

    pub fn relative_path(&self) -> Option<&str> {
        match &self.0 {
            Reference::File { relative_path, .. } => relative_path.as_deref(),
            Reference::Url(_) => None,
        }
    }

    pub fn url_text(&self) -> Option<&str> {
        match &self.0 {
            Reference::Url(url) => Some(url),
            Reference::File { .. } => None,
        }
    }
}

/// The host asset an image or video is read from (TS `MediaActionSource.asset`).
#[derive(Clone, Debug, PartialEq)]
pub struct MediaAsset {
    pub environment: crate::types::EnvironmentId,
    pub resource: t3_contracts::assets::AssetResource,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaSource {
    pub kind: MediaKind,
    pub name: String,
    pub src: Option<String>,
    pub reference: Option<MediaReference>,
    /// The file viewer can open it.
    pub can_open_file: bool,
    /// Where Save and Copy image read it from, before `src`.
    pub asset: Option<MediaAsset>,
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
    let unavailable = !can_read || (source.src.is_none() && source.asset.is_none());
    let item = |action, label, disabled| MediaMenuItem {
        action,
        label,
        disabled,
    };
    let mut items = Vec::new();
    match source.reference.as_ref().map(|reference| &reference.0) {
        Some(Reference::File { relative_path, .. }) => {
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
        Some(Reference::Url(_)) => items.push(item(MediaAction::CopyUrl, "Copy URL", false)),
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
    match (action, reference.map(|reference| &reference.0)) {
        (MediaAction::CopyFullPath, Some(Reference::File { path, .. })) => {
            Some((format_file_path_for_clipboard(path, path), "Path copied"))
        }
        (
            MediaAction::CopyRelativePath,
            Some(Reference::File {
                path,
                relative_path: Some(relative),
            }),
        ) => Some((
            format_file_path_for_clipboard(relative, path),
            "Path copied",
        )),
        (MediaAction::CopyUrl, Some(Reference::Url(url))) => Some((url.clone(), "URL copied")),
        _ => None,
    }
}

/// A chat image or video drawn from a host asset, with the workspace-relative path its "Open in
/// file viewer" opens.
#[derive(Clone, Debug, PartialEq)]
pub struct AssetMediaActions {
    pub source: MediaSource,
    /// Set exactly when `source.can_open_file` is.
    pub open_file: Option<String>,
}

/// `assetMediaActionsSource`: the reference of a host asset (its file path, joined onto the
/// workspace for a workspace file, else the authored URL), and "Open in file viewer" for a file
/// inside the workspace.
pub fn asset_media_actions_source(
    resource: &t3_contracts::assets::AssetResource,
    kind: MediaKind,
    name: &str,
    src: Option<String>,
    workspace_root: Option<&str>,
    original_url: Option<&str>,
) -> AssetMediaActions {
    use t3_contracts::assets::AssetResource;
    let path = match resource {
        AssetResource::MediaFile { path, .. } => Some(path.0.clone()),
        AssetResource::WorkspaceFile { path, .. } => {
            workspace_root.map(|root| format!("{}/{}", root.trim_end_matches(['/', '\\']), path.0))
        }
        _ => None,
    };
    let reference = match path {
        Some(path) => Some(MediaReference::file(&path, workspace_root)),
        None => original_url.and_then(MediaReference::url),
    };
    let open_file = matches!(
        resource,
        AssetResource::MediaFile { .. } | AssetResource::WorkspaceFile { .. }
    )
    .then(|| {
        reference
            .as_ref()
            .and_then(MediaReference::relative_path)
            .filter(|relative| !relative.is_empty())
            .map(str::to_owned)
    })
    .flatten();
    AssetMediaActions {
        source: MediaSource {
            kind,
            name: name.to_owned(),
            src,
            reference,
            can_open_file: open_file.is_some(),
            asset: None,
        },
        open_file,
    }
}

/// `mediaReferenceFileName`: a file's last path segment, or a URL path's, percent-decoded where
/// that is valid UTF-8.
pub fn media_reference_file_name(reference: &MediaReference) -> Option<String> {
    let name = match &reference.0 {
        Reference::File { path, .. } => {
            let windows = is_windows_absolute_path(path) || path.starts_with("//");
            let last = if windows {
                path.rsplit(['\\', '/']).next()
            } else {
                path.rsplit('/').next()
            };
            return last.filter(|name| !name.is_empty()).map(str::to_owned);
        }
        Reference::Url(url) => {
            let absolute = if url.starts_with("//") {
                format!("https:{url}")
            } else {
                url.clone()
            };
            let parsed = url::Url::parse(&absolute).ok()?;
            parsed.path().rsplit('/').next()?.to_owned()
        }
    };
    if name.is_empty() {
        return None;
    }
    Some(
        percent_encoding::percent_decode_str(&name)
            .decode_utf8()
            .map_or(name.clone(), |decoded| decoded.into_owned()),
    )
}

/// `mediaFileName`: the name a save suggests (before `safe_file_name`): the reference's file
/// name, else the media's name, else its kind.
pub fn media_file_name(source: &MediaSource) -> String {
    source
        .reference
        .as_ref()
        .and_then(media_reference_file_name)
        .or_else(|| (!source.name.is_empty()).then(|| source.name.clone()))
        .unwrap_or_else(|| {
            match source.kind {
                MediaKind::Image => "image",
                MediaKind::Video => "video",
            }
            .to_owned()
        })
}

/// The tooltip: the file's path or the URL.
pub fn tooltip(source: &MediaSource) -> Option<String> {
    match source.reference.as_ref().map(|reference| &reference.0) {
        Some(Reference::File { path, .. }) => Some(path.clone()),
        Some(Reference::Url(url)) => Some(url.clone()),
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
            asset: None,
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
        let source = image(Some(MediaReference::file(
            "/repo/shots/a.png",
            Some("/repo"),
        )));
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
        let mut source = image(MediaReference::url("https://a.example/x.png"));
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
        let windows = MediaReference::file("C:/repo/shots/a.png", Some("c:\\repo"));
        assert_eq!(
            clipboard_text(MediaAction::CopyFullPath, Some(&windows)),
            Some(("C:\\repo\\shots\\a.png".into(), "Path copied"))
        );
        assert_eq!(
            clipboard_text(MediaAction::CopyRelativePath, Some(&windows)),
            Some(("shots\\a.png".into(), "Path copied"))
        );
        let url = MediaReference::url("https://a.example/x.png").expect("http");
        assert_eq!(
            clipboard_text(MediaAction::CopyUrl, Some(&url)),
            Some(("https://a.example/x.png".into(), "URL copied"))
        );
        assert_eq!(clipboard_text(MediaAction::CopyUrl, Some(&windows)), None);
    }

    /// `mediaReference.test.ts`: the path is kept as given; only a path inside the workspace,
    /// once `.` and `..` are resolved, gets a relative path.
    #[test]
    fn relative_paths_follow_media_file_reference() {
        for (path, root, relative) in [
            (
                "/work/project/./media/../clip.mp4",
                "/work/project/",
                Some("clip.mp4"),
            ),
            ("/work/project-other/clip.mp4", "/work/project", None),
            (
                "C:\\WORK\\project\\media\\..\\Clip.mp4",
                "c:/work/project/",
                Some("Clip.mp4"),
            ),
            (
                "\\\\Server\\Share\\Project\\Clip.mp4",
                "//server/share/project",
                Some("Clip.mp4"),
            ),
            // Windows reads `//server/share` like `\\server\share` (review finding 10).
            (
                "//Server/Share/Proj/Clip.mp4",
                "\\\\server\\share\\proj",
                Some("Clip.mp4"),
            ),
            ("//Server/Share/Proj/Clip.mp4", "/Server/Share/Proj", None),
            ("/work/project/../../etc/passwd", "/work/project", None),
            ("/work/project/a/../../../etc/passwd", "/work/project", None),
            ("/work/project", "/work/project", None),
            ("relative/clip.mp4", "/work", None),
        ] {
            let reference = MediaReference::file(path, Some(root));
            assert_eq!(reference.path(), Some(path));
            assert_eq!(reference.relative_path(), relative, "{path} in {root}");
        }
        assert_eq!(MediaReference::file("/a/b.png", None).relative_path(), None);
    }

    #[test]
    fn a_path_outside_the_workspace_offers_no_relative_copy() {
        let escaped = MediaReference::file("/work/project/../../etc/passwd", Some("/work/project"));
        assert_eq!(
            clipboard_text(MediaAction::CopyRelativePath, Some(&escaped)),
            None
        );
        let source = image(Some(escaped));
        assert!(
            !media_menu(&source, true, true, true)
                .iter()
                .any(|item| item.action == MediaAction::CopyRelativePath)
        );
    }

    /// The same folders on another drive or share are not inside the workspace.
    #[test]
    fn a_path_on_another_drive_or_share_offers_no_relative_copy() {
        for (path, root) in [
            ("D:/repo/shot.png", "C:/repo"),
            ("d:\\repo\\shot.png", "c:\\repo"),
            ("//other/share/shot.png", "//server/share"),
        ] {
            assert_eq!(
                MediaReference::file(path, Some(root)).relative_path(),
                None,
                "{path} in {root}"
            );
        }
        assert_eq!(
            MediaReference::file("C:/repo/shot.png", Some("c:\\repo")).relative_path(),
            Some("shot.png")
        );
    }

    /// `mediaUrlReference`: only `http`, `https` and protocol-relative URLs are references.
    #[test]
    fn only_web_urls_are_media_references() {
        for url in [
            "https://a.example/x.png",
            "HTTP://a.example/x.png",
            "//cdn.example/clip%20one%2Emp4?sig=a+b#t=2",
        ] {
            assert_eq!(
                MediaReference::url(url).and_then(|r| r.url_text().map(str::to_owned)),
                Some(url.to_owned())
            );
        }
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:image/png;base64,AA==",
            "/relative/x.png",
            "https://",
            "  https://a.example/x.png",
        ] {
            assert_eq!(MediaReference::url(url), None, "{url}");
        }
    }

    #[test]
    fn asset_media_names_its_file_and_opens_it_only_inside_the_workspace() {
        use t3_contracts::{
            assets::AssetResource, base_schemas::ThreadId,
            base_schemas::TrimmedNonEmptyString as Text,
        };
        let workspace = AssetResource::WorkspaceFile {
            thread_id: ThreadId("t".into()),
            path: Text("shots/a.png".into()),
        };
        let actions = asset_media_actions_source(
            &workspace,
            MediaKind::Image,
            "a",
            Some("blob:x".into()),
            Some("/repo/"),
            None,
        );
        assert_eq!(
            actions
                .source
                .reference
                .as_ref()
                .and_then(MediaReference::path),
            Some("/repo/shots/a.png")
        );
        assert_eq!(actions.open_file.as_deref(), Some("shots/a.png"));
        assert!(actions.source.can_open_file);

        let outside = AssetResource::MediaFile {
            thread_id: ThreadId("t".into()),
            path: Text("/repo/../etc/passwd.png".into()),
            disposition: None,
            host_only: None,
        };
        let actions =
            asset_media_actions_source(&outside, MediaKind::Image, "a", None, Some("/repo"), None);
        assert_eq!(actions.open_file, None);
        assert!(!actions.source.can_open_file);
        assert_eq!(
            clipboard_text(
                MediaAction::CopyRelativePath,
                actions.source.reference.as_ref()
            ),
            None
        );

        // Without a workspace a workspace file has no path; the authored URL is used if it is web.
        let actions = asset_media_actions_source(
            &workspace,
            MediaKind::Video,
            "v",
            None,
            None,
            Some("javascript:alert(1)"),
        );
        assert_eq!(actions.source.reference, None);
        let attachment = AssetResource::ToolOutputImage {
            thread_id: ThreadId("t".into()),
            item_id: t3_contracts::base_schemas::TurnItemId("i".into()),
            index: 0,
        };
        let actions = asset_media_actions_source(
            &attachment,
            MediaKind::Image,
            "i",
            None,
            Some("/repo"),
            Some("https://a.example/i.png"),
        );
        assert_eq!(
            actions
                .source
                .reference
                .as_ref()
                .and_then(MediaReference::url_text),
            Some("https://a.example/i.png")
        );
        assert!(!actions.source.can_open_file);
    }

    #[test]
    fn a_save_suggests_the_references_file_name_then_the_media_name() {
        let named = |reference| MediaSource {
            name: String::new(),
            ..image(reference)
        };
        assert_eq!(
            media_file_name(&image(Some(MediaReference::file(
                "/repo/shots/a b.png",
                None
            )))),
            "a b.png"
        );
        assert_eq!(
            media_file_name(&image(Some(MediaReference::file("C:\\shots\\x.png", None)))),
            "x.png"
        );
        assert_eq!(
            media_file_name(&image(MediaReference::url(
                "https://a.example/p/%E2%9C%93.png?x=1"
            ))),
            "\u{2713}.png"
        );
        // Not valid UTF-8 once decoded: kept as written.
        assert_eq!(
            media_file_name(&image(MediaReference::url("https://a.example/%FF.png"))),
            "%FF.png"
        );
        assert_eq!(
            media_file_name(&image(MediaReference::url("https://a.example/"))),
            "shot.png"
        );
        assert_eq!(media_file_name(&named(None)), "image");
    }
}
