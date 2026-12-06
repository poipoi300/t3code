//! Port of apps/web/src/components/files/FilePreviewPanel.tsx FilePreviewPanel (read-only), with
//! ReadOnlySourcePreview.tsx, FileMarkdownPreview.tsx, PreviewImage(Content).tsx,
//! FileBreadcrumbs.tsx (crumbs) and fileSurfaceChrome.tsx. Path rules, preview modes, reads and
//! signed URLs are the client's `workspace::project_files`; this file draws them.
//!
//! Dropped classes: `in-data-[preview-panel-mode=inline]:*` (PNL-HOST hosts every surface in
//! one panel placement; there is no inline preview mode), `scrollbar-gutter-both`.

use std::rc::Rc;

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    types::{EnvironmentId, ThreadKey},
    workspace::project_files::{
        FilesWorkspace,
        assets::{AssetReadError, AttachmentPreview, attachment_preview},
        large_text::{self, LargeText, RangeFetch},
        preview::{self, AssetKind, CrumbKind, PathKinds, RenderedMode},
        read::FileReadView,
    },
};
use t3_contracts::{
    assets::AssetResource, base_schemas::TrimmedNonEmptyString,
    chat_attachment::ChatFileAttachment, project::ProjectFileFailure,
};

use super::file_formats::{self, PlaybackKind};
use super::files_tree::{
    FileBrowserProps, FilesRuntime, file_browser_panel, file_explorer_pane, files_runtime,
    problem_text,
};
use super::{Action, PanelHost, PanelRegistration, SurfaceContent, SurfaceContext, SurfaceKind};
use crate::i18n::{Text, Value, t, tr};
use crate::runtime::Shared;
use crate::screens::thread::blocks::{
    code::{CodeHighlightState, code_chunk_row, highlighted_chunk},
    flatten::CodeChunk,
};
use crate::theme::{cn, tw};
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::icon::{Icon, icon_with_class};
use crate::ui::toggle::{self, toggle};
use crate::ui::tooltip::{TooltipOptions, tooltip, tooltip_create_handle};

use crate::runtime::tasks::watch;

/// The client file read the viewer draws (`ProjectFiles::read_file`).
pub trait FileReadHandle {
    fn view(&self) -> FileReadView;
    fn changes(&self) -> LocalBoxStream<'static, ()>;
    fn refresh(&self);
    fn observe_mutation(&self, mutation: Option<&str>);
}

/// The viewer's client services (`runtime/services/files.rs`).
pub trait FileViewerService {
    fn workspace(&self, thread: &ThreadKey) -> Option<FilesWorkspace>;
    fn workspace_mutation(&self, thread: &ThreadKey) -> Option<String>;
    fn can_write(&self, environment: &EnvironmentId) -> bool;
    fn read(
        &self,
        environment: &EnvironmentId,
        cwd: &str,
        relative_path: &str,
    ) -> Rc<dyn FileReadHandle>;
    fn asset_bytes(
        &self,
        environment: &EnvironmentId,
        resource: AssetResource,
        limit: usize,
        revision: Option<String>,
    ) -> LocalBoxFuture<'static, Result<Vec<u8>, AssetReadError>>;
    /// Ranged reads of one minted URL (`ProjectFiles::asset_ranges`), for text past the 1 MB
    /// read. A viewer without the route reads nothing.
    fn asset_ranges(
        &self,
        _environment: &EnvironmentId,
        _resource: AssetResource,
        _revision: Option<String>,
    ) -> RangeFetch {
        large_text::unavailable_ranges()
    }
}

#[derive(Clone)]
pub(super) struct PreviewAsset {
    pub viewer: FileViewerRuntime,
    pub environment: EnvironmentId,
    pub resource: AssetResource,
    pub revision: Option<String>,
}

#[derive(Clone)]
pub struct FileViewerRuntime(pub Rc<dyn FileViewerService>);

pub fn file_viewer_runtime() -> Option<FileViewerRuntime> {
    use_context::<FileViewerRuntime>().or_else(|| {
        crate::runtime::rt()
            .backend()
            .client()
            .map(|client| crate::runtime::services::files::file_viewer(&client))
    })
}

/// The Files kind for PNL-HOST's registry: the launcher opens the workspace tree; file and
/// attachment surfaces (from the tree, file links and breadcrumbs) render here too.
pub fn files_panel_registration(host: PanelHost) -> PanelRegistration {
    let mut registration = PanelRegistration::new(
        SurfaceKind::Files,
        Prop::new(None::<Text>),
        move |key| host.apply(&key, Action::Open("files".into())),
        move |context| file_preview_panel(context).into_element(),
    );
    registration.title = Some(Rc::new(|surface: &super::Surface| match &surface.content {
        SurfaceContent::File { relative_path, .. } => SharedString::from(
            relative_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(relative_path)
                .to_owned(),
        ),
        _ => SharedString::from(t("Files")),
    }));
    // The menu's popup is built outside this scope, so the viewer is found here.
    let viewer = use_context::<FileViewerRuntime>().or_else(|| {
        use_context::<crate::runtime::Rt>()
            .and_then(|rt| rt.backend().client())
            .map(|client| crate::runtime::services::files::file_viewer(&client))
    });
    registration.tab_menu = Some(Rc::new(move |context| {
        file_tab_menu(context, viewer.clone()).into_element()
    }));
    registration
}

/// RightPanelTabs' "Copy path" for a workspace file tab (not an attachment): the path relative
/// to the workspace, with Windows separators when the workspace is a Windows path.
fn file_tab_menu(context: SurfaceContext, viewer: Option<FileViewerRuntime>) -> impl IntoElement {
    let relative = context
        .surface
        .get_untracked()
        .and_then(|surface| match surface.content {
            SurfaceContent::File {
                relative_path,
                attachment: None,
                ..
            } => Some(relative_path),
            _ => None,
        });
    let cwd = viewer
        .and_then(|viewer| viewer.0.workspace(&context.thread))
        .map(|workspace| workspace.cwd)
        .unwrap_or_default();
    view().child(relative.map(|relative| {
        let host = t3_client::view_logic::session::links::resolve_path_link_target(&relative, &cwd);
        let path =
            t3_client::preview::media_actions::format_file_path_for_clipboard(&relative, &host);
        crate::ui::menu::menu_item(
            t("Copy path"),
            crate::ui::menu::ItemOptions::default(),
            text(t("Copy path")),
            move || {
                set_clipboard(path.clone());
                crate::ui::toast::toast_manager().add(crate::ui::toast::ToastOptions {
                    variant: crate::ui::toast::Variant::Success,
                    title: Text::from("Path copied"),
                    description: Some(Text::content(path.clone())),
                    ..Default::default()
                });
            },
        )
    }))
}

/// What the surface shows; a change mounts it anew. The line it reveals is [`LineReveal`].
#[derive(Clone, Debug, Default, PartialEq)]
struct Target {
    relative_path: Option<String>,
    folder_trail: Option<String>,
    attachment: Option<ChatFileAttachment>,
}

fn target(surface: &Option<super::Surface>) -> Target {
    match surface.as_ref().map(|s| &s.content) {
        Some(SurfaceContent::File {
            relative_path,
            attachment,
            folder_trail,
            ..
        }) => Target {
            relative_path: Some(relative_path.clone()),
            folder_trail: folder_trail.clone(),
            attachment: attachment.clone(),
        },
        Some(SurfaceContent::Files { folder_trail }) => Target {
            folder_trail: folder_trail.clone(),
            ..Target::default()
        },
        _ => Target::default(),
    }
}

/// The line a File surface asks for. FilePreviewPanel passes `revealLine` and `revealRequestId`
/// down as props, so a new reveal in an open file scrolls it without reading the file again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LineReveal {
    line: Option<i64>,
    request: u64,
}

fn line_reveal(surface: &Option<super::Surface>) -> LineReveal {
    match surface.as_ref().map(|s| &s.content) {
        Some(SurfaceContent::File {
            reveal_line,
            reveal_request_id,
            ..
        }) => LineReveal {
            line: *reveal_line,
            request: *reveal_request_id,
        },
        _ => LineReveal::default(),
    }
}

/// A requested line as a 1-based index, saturating where `usize` is narrower than `i64`.
fn line_number(line: i64) -> usize {
    usize::try_from(line.max(1)).unwrap_or(usize::MAX)
}

/// Port of FilePreviewPanel, from the surface PNL-HOST hands its renderer.
pub fn file_preview_panel(context: SurfaceContext) -> impl IntoElement {
    let (Some(files), Some(viewer)) = (files_runtime(), file_viewer_runtime()) else {
        // RightPanelSurfaceContent renders nothing without a workspace.
        return view().into_element();
    };
    let thread = context.thread.clone();
    let environment = thread.environment.clone();
    let workspace = signal(viewer.0.workspace(&thread));
    let mutation = signal(viewer.0.workspace_mutation(&thread));
    let access = signal(files.0.read_access(&environment));
    let can_write = signal(viewer.0.can_write(&environment));
    {
        let mut changes = files.0.access_changes(&environment);
        let viewer = viewer.clone();
        let files = files.clone();
        let thread = thread.clone();
        // The client's store and connection change outside NSH; the task ends with the surface.
        watch(async move {
            while changes.next().await.is_some() {
                let alive = workspace.try_set(viewer.0.workspace(&thread))
                    && mutation.try_set(viewer.0.workspace_mutation(&thread))
                    && access.try_set(files.0.read_access(&thread.environment))
                    && can_write.try_set(viewer.0.can_write(&thread.environment));
                if !alive {
                    return;
                }
            }
        });
    }
    let surface = context.surface;
    let target = computed(move || surface.with(target));
    let reveal = computed(move || surface.with(line_reveal));
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .test_id("file-preview-panel")
        .child(dynamic(move || {
            let target = target.get();
            if let Some(attachment) = target.attachment {
                return Some(untracked(|| {
                    attachment_file_preview(
                        viewer.clone(),
                        environment.clone(),
                        attachment,
                        context.visible,
                    )
                    .into_element()
                }));
            }
            let workspace = workspace.get()?;
            let access = access.get();
            Some(untracked(|| {
                if !access.allowed {
                    return access_state(access).into_element();
                }
                file_surface(SurfaceProps {
                    files: files.clone(),
                    viewer: viewer.clone(),
                    host: context.host,
                    thread: thread.clone(),
                    workspace,
                    target,
                    reveal,
                    mutation,
                    can_write,
                    visible: context.visible,
                })
                .into_element()
            }))
        }))
        .into_element()
}

fn access_state(access: t3_client::services::filesystem::ReadAccess) -> impl IntoElement {
    if access.pending {
        view()
            .app_class(tw("flex min-h-0 flex-1 items-center justify-center gap-2 text-sm text-muted-foreground"))
            // Spinner: a static glyph; a spinning one repaints continuously.
            .child(icon_with_class(Icon::LoaderCircle, "size-4"))
            .child(text(t("Checking file access...")))
            .into_element()
    } else {
        view()
            .app_class(tw("p-4 text-sm text-muted-foreground"))
            .child(text(match access.error {
                Some(error) => Text::client_key(error).resolve(),
                None => SharedString::from(t("This connection cannot read host files.")),
            }))
            .into_element()
    }
}

struct SurfaceProps {
    files: FilesRuntime,
    viewer: FileViewerRuntime,
    host: PanelHost,
    thread: ThreadKey,
    workspace: FilesWorkspace,
    target: Target,
    reveal: Memo<LineReveal>,
    mutation: Signal<Option<String>>,
    can_write: Signal<bool>,
    visible: Memo<bool>,
}

fn preference_bool(files: &FilesRuntime, key: &'static str, default: bool) -> Signal<bool> {
    let value = signal(default);
    let service = files.0.clone();
    watch(async move {
        if let Some(saved) = service.preference(key).await.and_then(|v| v.as_bool()) {
            value.try_set(saved);
        }
    });
    value
}

/// FileSurfaceAction: a ghost icon button with its tooltip.
pub(super) fn file_surface_button(
    label: String,
    icon: Icon,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let caption = label.clone();
    view()
        .app_class(tw("inline-flex shrink-0"))
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions::default(),
            text(caption),
        ))
        .child(button(
            ButtonContent::Custom {
                label,
                child: icon_with_class(icon, "size-3.5").into_element(),
            },
            ButtonVariant::Ghost,
            ButtonSize::IconSm,
            disabled,
            on_press,
        ))
}

/// FileSurfaceAction with `pressed`: a ghost toggle whose name and glyph follow its state. NSH's
/// toggle takes a fixed name and a press must not dispose its own control, so both states stay
/// mounted and the inactive one is hidden (as rows/plan.rs keeps both of its buttons).
pub(super) fn file_surface_toggle(
    pressed: Memo<bool>,
    label: impl Fn(bool) -> String,
    icon: impl Fn(bool) -> Icon,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let on_press = Rc::new(on_press);
    let half = |state: bool| {
        let on_press = on_press.clone();
        let name = label(state);
        view()
            .app_class(move || {
                Some(tw(if pressed.get() == state {
                    "inline-flex shrink-0"
                } else {
                    "hidden"
                }))
            })
            .tooltip(tooltip(
                tooltip_create_handle(),
                TooltipOptions::default(),
                text(name.clone()),
            ))
            .child(toggle(
                toggle::Content::slot(name, icon_with_class(icon(state), "size-3.5")),
                toggle::Variant::Ghost,
                toggle::Size::Sm,
                move || state,
                || false,
                move |_| on_press(),
            ))
    };
    view()
        .app_class(tw("inline-flex shrink-0"))
        .child(half(false))
        .child(half(true))
}

const FILE_SURFACE_SUBHEADER_CLASS: &str =
    "flex h-10 min-h-10 shrink-0 items-center gap-2 border-b border-border/60 bg-background px-3";

fn file_surface(props: SurfaceProps) -> impl IntoElement {
    let SurfaceProps {
        files,
        viewer,
        host,
        thread,
        workspace,
        target,
        reveal,
        mutation,
        can_write,
        visible,
    } = props;
    let environment = thread.environment.clone();
    let cwd = workspace.cwd.clone();
    let relative_path = preview::resolve_file_preview_path(target.relative_path.as_deref(), &cwd);
    let read = relative_path
        .as_ref()
        .map(|path| viewer.0.read(&environment, &cwd, path));
    let file = signal(read.as_ref().map(|r| r.view()).unwrap_or_default());
    if let Some(read) = read.clone() {
        let mut changes = read.changes();
        let observed = read.clone();
        watch(async move {
            while changes.next().await.is_some() {
                // The read lives as long as this task; `file` goes with the surface.
                if !file.try_set(read.view()) {
                    return;
                }
            }
        });
        effect(move || {
            let token = mutation.get();
            if visible.get() {
                untracked(|| observed.observe_mutation(token.as_deref()));
            }
        });
    }
    let kinds = relative_path
        .as_deref()
        .map(|p| PathKinds::of(p, false))
        .unwrap_or_default();
    let host_file = relative_path.as_deref().is_some_and(preview::is_host_path);
    let folder_trail = target.folder_trail.clone();
    let has_trail = folder_trail.is_some();
    let is_folder = computed(move || {
        file.with(|f| f.is_not_file || (has_trail && f.data.is_none() && f.error.is_none()))
    });
    let breadcrumb_path = relative_path
        .clone()
        .or_else(|| folder_trail.as_ref().map(|_| String::new()));
    let breadcrumb_trail = breadcrumb_path
        .as_deref()
        .map(|path| preview::retained_breadcrumb_trail(folder_trail.as_deref(), path));
    let explorer_open = preference_bool(&files, preview::FILE_EXPLORER_STORAGE_KEY, true);
    let render_markdown = preference_bool(&files, preview::RENDER_MARKDOWN_STORAGE_KEY, false);
    let render_browser = preference_bool(&files, preview::RENDER_BROWSER_FILE_STORAGE_KEY, true);
    let render_table = preference_bool(&files, preview::RENDER_TABLE_STORAGE_KEY, true);
    let word_wrap = signal(false);
    let handled_reveal = signal(None::<(String, u64)>);
    let reveal_handled = {
        let path = target.relative_path.clone();
        computed(move || {
            let reveal = reveal.get();
            reveal.line.is_none()
                || handled_reveal.get() == path.clone().map(|p| (p, reveal.request))
        })
    };
    let requested_line = computed(move || {
        let reveal = reveal.get();
        reveal.line.map(|line| (line, reveal.request))
    });
    // Nothing here lays Mermaid out, so a diagram has no rendered mode to switch to.
    let rendered_mode = kinds
        .rendered_mode()
        .filter(|mode| *mode != RenderedMode::Mermaid);
    let (rendered, rendered_pref) = match rendered_mode {
        Some(RenderedMode::Markdown) => (
            computed(move || render_markdown.get() && reveal_handled.get()),
            Some((render_markdown, preview::RENDER_MARKDOWN_STORAGE_KEY)),
        ),
        Some(RenderedMode::Table) => (
            computed(move || render_table.get() && reveal_handled.get()),
            Some((render_table, preview::RENDER_TABLE_STORAGE_KEY)),
        ),
        Some(RenderedMode::Html) => (
            computed(move || render_browser.get() && reveal_handled.get()),
            Some((render_browser, preview::RENDER_BROWSER_FILE_STORAGE_KEY)),
        ),
        Some(RenderedMode::Mermaid) | None => (computed(|| false), None),
    };
    let render_browser_file = computed(move || kinds.pdf || (kinds.html && rendered.get()));
    let shows_raw_text = computed(move || {
        relative_path_is_some(&file)
            && !is_folder.get()
            && !kinds.media()
            && !(rendered_mode.is_some() && rendered.get())
            && !render_browser_file.get()
            && !kinds.document
    });
    let preview_path = {
        let path = relative_path.clone();
        computed(move || if is_folder.get() { None } else { path.clone() })
    };
    let show_explorer = computed(move || {
        preview::should_show_file_explorer(
            preview_path.get().as_deref(),
            explorer_open.get(),
            false,
        )
    });

    let on_open_file: Rc<dyn Fn(String)> = {
        let thread = thread.clone();
        Rc::new(move |path: String| host.apply(&thread, Action::OpenFile { path, line: None }))
    };
    let surface_id = match &relative_path {
        Some(path) => format!("file:{path}"),
        None => "files".to_owned(),
    };

    let subheader =
        breadcrumb_path
            .clone()
            .zip(breadcrumb_trail.clone())
            .map(|(crumb_path, trail)| {
                let files_for_toggle = files.clone();
                let nav_thread = thread.clone();
                let nav_surface = surface_id.clone();
                let trail_for_nav = trail.clone();
                let navigate = Rc::new(move |crumb: String| {
                    let path = if preview::breadcrumb_path_of(&trail_for_nav) == crumb {
                        trail_for_nav.clone()
                    } else {
                        crumb
                    };
                    let keep_source = !is_folder.get_untracked();
                    host.apply(
                        &nav_thread,
                        Action::NavigateFolder {
                            surface: nav_surface.clone(),
                            trail: preview::retained_breadcrumb_trail(Some(&trail_for_nav), &path),
                            path,
                            keep_source,
                        },
                    );
                });
                let open = on_open_file.clone();
                view()
                    .app_class(tw(FILE_SURFACE_SUBHEADER_CLASS))
                    .child(scroll().horizontal().app_class(tw("min-w-0 flex-1")).child(
                        file_breadcrumbs(
                            &workspace.project_name,
                            &crumb_path,
                            &trail,
                            navigate,
                            open.clone(),
                            (!preview::is_host_path(&crumb_path)).then(|| CrumbMenus {
                                files: files_for_toggle.clone(),
                                environment: environment.clone(),
                                cwd: workspace.cwd.clone(),
                                project_name: workspace.project_name.clone(),
                                current_file: crumb_path.clone(),
                                open_file: open,
                            }),
                        ),
                    ))
                    .child(rendered_mode.zip(rendered_pref).map(|(mode, (pref, key))| {
                        let files = files_for_toggle.clone();
                        let path = target.relative_path.clone();
                        file_surface_toggle(
                            rendered,
                            move |on| t(mode.toggle_label(on)),
                            move |on| {
                                if on {
                                    Icon::CodeXml
                                } else if mode == RenderedMode::Table {
                                    Icon::Table2
                                } else {
                                    Icon::Eye
                                }
                            },
                            move || {
                                let pressed = !rendered.get_untracked();
                                pref.set(pressed);
                                files.0.set_preference(key, serde_json::json!(pressed));
                                handled_reveal.set(if pressed {
                                    path.clone().map(|p| (p, reveal.get_untracked().request))
                                } else {
                                    None
                                });
                            },
                        )
                    }))
                    .child(when(
                        move || shows_raw_text.get(),
                        move || {
                            file_surface_toggle(
                                computed(move || word_wrap.get()),
                                |on| {
                                    if on {
                                        t("Disable word wrap")
                                    } else {
                                        t("Enable word wrap")
                                    }
                                },
                                |_| Icon::TextWrap,
                                move || word_wrap.set(!word_wrap.get_untracked()),
                            )
                        },
                    ))
                    .child((!host_file).then(|| {
                        let files = files_for_toggle.clone();
                        when(
                            move || preview_path.with(Option::is_some),
                            move || {
                                let files = files.clone();
                                file_surface_toggle(
                                    computed(move || explorer_open.get()),
                                    |on| {
                                        if on {
                                            t("Hide file explorer")
                                        } else {
                                            t("Show file explorer")
                                        }
                                    },
                                    |_| Icon::FolderTree,
                                    move || {
                                        let next = !explorer_open.get_untracked();
                                        explorer_open.set(next);
                                        files.0.set_preference(
                                            preview::FILE_EXPLORER_STORAGE_KEY,
                                            serde_json::json!(next),
                                        );
                                    },
                                )
                            },
                        )
                    }))
            });

    let read_only_banner = (relative_path.is_some() && !host_file).then(|| {
        when(
            move || !can_write.get(),
            || {
                view()
                    .app_class(tw(
                        "shrink-0 border-b px-3 py-1.5 text-2xs text-muted-foreground",
                    ))
                    .child(text(t(
                        "Read-only connection. Unsaved edits are kept until write access returns.",
                    )))
            },
        )
    });
    let truncated_banner = when(
        move || {
            preview_path.with(Option::is_some)
                && !kinds.media()
                && !render_browser_file.get()
                && file.with(|f| f.data.as_ref().is_some_and(|d| d.truncated))
                && (kinds.markdown || kinds.mermaid || kinds.html)
        },
        move || {
            let bytes = file.with(|f| f.data.as_ref().map_or(0, |d| d.byte_length));
            view()
                .app_class(tw("shrink-0 border-b border-warning/20 bg-warning-surface px-3 py-1.5 text-2xs text-warning-foreground"))
                .child(text(tr(
                    "Preview limited to the first 1 MB of a {bytes} byte file.",
                    &[("bytes", Value::Text(crate::i18n::formats().decimal(bytes as f64)))],
                )))
        },
    );

    let mermaid_banner = kinds.mermaid.then(|| {
        when(
            move || preview_path.with(Option::is_some) && relative_path_is_some(&file),
            file_formats::mermaid_notice,
        )
    });

    let content = {
        let relative_path = relative_path.clone();
        let viewer = viewer.clone();
        let environment = environment.clone();
        let cwd = cwd.clone();
        let thread_id = thread.thread.clone();
        view()
            .app_class(move || Some(tw(&cn([Some("min-w-0 flex-1 flex-col overflow-hidden"), Some(if preview_path.with(Option::is_some) { "flex" } else { "hidden" })]))))
            .child(dynamic(move || {
                let path = relative_path.clone()?;
                if is_folder.get() {
                    return None;
                }
                let absolute = t3_client::view_logic::session::links::resolve_path_link_target(&path, &cwd);
                let asset = |resource, revision| PreviewAsset {
                    viewer: viewer.clone(),
                    environment: environment.clone(),
                    resource,
                    revision,
                };
                // FilePreviewPanel's `actionsSource`: the file's path, relative to the workspace.
                // Save and Copy image read the file through a fresh URL of the same resource.
                let actions = |kind, resource: &AssetResource| t3_client::preview::media_actions::MediaSource {
                    kind,
                    name: path.clone(),
                    src: None,
                    reference: Some(t3_client::preview::media_actions::MediaReference::file(&absolute, Some(&cwd))),
                    can_open_file: false,
                    asset: Some(t3_client::preview::media_actions::MediaAsset {
                        environment: environment.clone(),
                        resource: resource.clone(),
                    }),
                };
                if kinds.image {
                    let resource = preview::workspace_asset_resource(AssetKind::WorkspaceFile, &thread_id, false, &cwd, &absolute);
                    let actions = actions(t3_client::preview::media_actions::MediaKind::Image, &resource);
                    let asset = asset(resource, mutation.get());
                    return Some(untracked(|| file_formats::image_preview(asset, path, Some(actions))));
                }
                let notebook = preview::office_preview_kind(&path) == Some("ipynb");
                let playback = if kinds.video {
                    Some(file_formats::PlaybackKind::Video)
                } else if kinds.audio {
                    Some(file_formats::PlaybackKind::Audio)
                } else {
                    None
                };
                if let Some(kind) = playback {
                    let resource = preview::workspace_asset_resource(AssetKind::MediaFile, &thread_id, false, &cwd, &absolute);
                    let actions = (kind == file_formats::PlaybackKind::Video)
                        .then(|| actions(t3_client::preview::media_actions::MediaKind::Video, &resource));
                    let asset = asset(resource, mutation.get());
                    return Some(untracked(|| file_formats::playback_preview(asset, kind, path, visible, actions)));
                }
                let name = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
                if kinds.pdf {
                    let resource = preview::workspace_asset_resource(AssetKind::MediaFile, &thread_id, false, &cwd, &absolute);
                    let asset = asset(resource, mutation.get());
                    // FilePreviewPanel's `documentKey`, without the revision: a new revision opens
                    // where the reader was, as TS's mounted document carries its view over.
                    let position = format!("{}:media-file:{}:{}", environment.0, thread_id.0, absolute);
                    return Some(untracked(|| file_formats::pdf_preview(asset, name, Some(position)).into_element()));
                }
                if render_browser_file.get() {
                    return None;
                }
                let rendered_now = rendered.get();
                let (data, error, read_error, missing) = file.with(|f| (f.data.clone(), f.error.clone(), f.read_error.clone(), f.missing));
                let binary_read = read_error.as_ref().is_some_and(|error| {
                    error.failure.as_ref().and_then(Option::as_ref) == Some(&ProjectFileFailure::BinaryFile)
                });
                let binary_kind = preview::binary_preview_kind(&path);
                let font = preview::is_workspace_font_preview_path(&path);
                if (font || binary_kind.is_some()) && (binary_read || data.is_some()) {
                    let resource = preview::workspace_asset_resource(AssetKind::WorkspaceFile, &thread_id, false, &cwd, &absolute);
                    let asset = asset(resource, mutation.get());
                    return Some(untracked(|| {
                        if font {
                            file_formats::font_preview(asset).into_element()
                        } else {
                            file_formats::binary_preview(asset, path, binary_kind).into_element()
                        }
                    }));
                }
                let office = preview::office_preview_kind(&path).filter(|_| !notebook);
                if let Some(office) = office
                    && (binary_read || data.is_some())
                {
                    return Some(match file_formats::OfficeKind::of(office) {
                        Some(kind) => {
                            let resource = preview::workspace_asset_resource(AssetKind::MediaFile, &thread_id, false, &cwd, &absolute);
                            let asset = asset(resource, mutation.get());
                            untracked(|| file_formats::office_preview(asset, kind).into_element())
                        }
                        // OpenDocument, EPUB and RTF have no viewer here.
                        None => untracked(|| file_formats::no_preview(t("Open it in an app that supports this format.")).into_element()),
                    });
                }
                if data.is_none() && (error.is_some() || missing) {
                    let message = match (&read_error, missing) {
                        (_, true) => Text::content(tr("'{path}' does not exist.", &[("path", Value::Text(path.clone()))])),
                        (Some(read_error), _) => {
                            let (text, owned) = preview::file_preview_read_error_message(read_error);
                            if owned { Text::client_key(text) } else { Text::content(text) }
                        }
                        (None, _) => error.as_ref().map(problem_text).unwrap_or_else(|| Text::content(String::new())),
                    };
                    let attempted = read_error.as_ref().and_then(|e| e.resolved_path.clone().flatten().or_else(|| e.operation_path.clone().flatten()));
                    let folder = read_error.as_ref().and_then(|e| e.cwd.clone().flatten()).map_or_else(|| cwd.clone(), |c| c.0);
                    return Some(untracked(|| read_failure(message, attempted, (!host_file).then_some(folder)).into_element()));
                }
                let Some(data) = data else {
                    return Some(untracked(|| file_surface_loading().into_element()));
                };
                // FilePreviewPanel: past the 1 MB read, text is read whole in ranges.
                if data.truncated
                    && !notebook
                    && !kinds.document
                    && !kinds.markdown
                    && !kinds.mermaid
                    && !kinds.html
                {
                    let resource = large_text_resource(&thread_id, &absolute);
                    let preview = LargeTextPreview {
                        viewer: viewer.clone(),
                        environment: environment.clone(),
                        resource,
                        revision: mutation.get(),
                        delimiter: kinds.delimiter.filter(|_| rendered_now),
                        wrapped: computed(move || word_wrap.get()),
                        reveal: requested_line,
                    };
                    return Some(untracked(|| workspace_large_text_preview(preview).into_element()));
                }
                if notebook && data.truncated {
                    let resource = preview::workspace_asset_resource(AssetKind::WorkspaceFile, &thread_id, false, &cwd, &absolute);
                    let asset = asset(resource, mutation.get());
                    return Some(untracked(|| file_formats::notebook_asset_preview(asset).into_element()));
                }
                Some(untracked(|| {
                    if notebook {
                        return file_formats::notebook_preview(&data.contents, data.byte_length).into_element();
                    }
                    if let Some(delimiter) = kinds.delimiter.filter(|_| rendered_now) {
                        return file_formats::delimited_table_preview(&data.contents, delimiter).into_element();
                    }
                    if kinds.markdown && rendered_now {
                        let contents = preview::mask_markdown_frontmatter(&data.contents).into_owned();
                        return scroll()
                            .app_class(tw("min-h-0 flex-1"))
                            .child(crate::screens::thread::markdown::base::chat_markdown_with_root_classes(
                                move || contents.clone(),
                                || false,
                                "mx-auto max-w-4xl px-6 py-5",
                            ))
                            .into_element();
                    }
                    read_only_source_preview(
                        path.clone(),
                        Shared(data.clone()),
                        computed(move || word_wrap.get()),
                        requested_line,
                    )
                    .into_element()
                }))
            }))
    };

    let explorer = {
        let files = files.clone();
        let environment = environment.clone();
        let cwd = cwd.clone();
        let project_name = workspace.project_name.clone();
        let relative = relative_path.clone();
        let row_width = signal(0.0_f32);
        let open = on_open_file.clone();
        view()
            .app_class(move || {
                Some(tw(if show_explorer.get() {
                    "flex min-h-0"
                } else {
                    "hidden"
                }))
            })
            .on_layout(move |bounds: &Bounds<Points>| row_width.set(bounds.size.width.0))
            .child(dynamic(move || {
                let resizable = preview_path.with(Option::is_some);
                let files = files.clone();
                let props = FileBrowserProps {
                    environment: environment.clone(),
                    cwd: cwd.clone(),
                    project_name: project_name.clone(),
                    selected_path: {
                        let relative = relative.clone();
                        computed(move || relative.clone())
                    },
                    reveal_id: computed(move || reveal.get().request),
                    on_open_file: open.clone(),
                    host_folder: false,
                    mutation: computed(move || mutation.get()),
                    visible,
                };
                Some(untracked(|| {
                    file_explorer_pane(
                        files.clone(),
                        resizable,
                        computed(move || row_width.get()),
                        file_browser_panel(files, props),
                    )
                    .into_element()
                }))
            }))
    };

    view()
        .app_class(tw(
            "flex min-h-0 flex-1 flex-col overflow-hidden bg-background",
        ))
        .child(subheader)
        .child(read_only_banner)
        .child(truncated_banner)
        .child(mermaid_banner)
        .child(
            view()
                .app_class(tw("flex min-h-0 flex-1 flex-row overflow-hidden"))
                .child(content)
                .child(explorer),
        )
}

fn relative_path_is_some(file: &Signal<FileReadView>) -> bool {
    file.with(|f| f.data.is_some())
}

/// FileSurfaceLoading: a static glyph in place of the spinner.
pub(super) fn file_surface_loading() -> impl IntoElement {
    view()
        .label(t("Loading file"))
        .app_class(tw(
            "flex min-h-0 flex-1 items-center justify-center text-muted-foreground",
        ))
        .child(icon_with_class(Icon::LoaderCircle, "size-6"))
}

fn read_failure(
    message: Text,
    attempted: Option<String>,
    folder: Option<String>,
) -> impl IntoElement {
    scroll().app_class(tw("flex min-h-0 flex-1 flex-col")).child(
        view()
            .app_class(tw("my-auto flex shrink-0 flex-col gap-3 px-6 py-6 text-center text-xs leading-relaxed"))
            .child(text(message.resolve()).app_class(tw("text-destructive")))
            .child(attempted.map(|path| {
                view()
                    .app_class(tw("text-muted-foreground"))
                    .child(text(t("Attempted path")))
                    .child(text(path).app_class(tw("block font-mono text-foreground")))
            }))
            .child(folder.map(|folder| {
                view()
                    .app_class(tw("text-muted-foreground"))
                    .child(text(tr(
                        "Workspace folder: {folder}. Check the link's path or locate the file in Files.",
                        &[("folder", Value::Text(folder))],
                    )))
            })),
    )
}

/// FileBreadcrumbs: the project, each folder and the file; folders navigate the surface.
fn file_breadcrumbs(
    project_name: &str,
    relative_path: &str,
    trail: &str,
    navigate: Rc<dyn Fn(String)>,
    open_file: Rc<dyn Fn(String)>,
    menus: Option<CrumbMenus>,
) -> impl IntoElement {
    let current = preview::breadcrumb_path_of(relative_path);
    let crumbs = preview::file_breadcrumbs(project_name, trail);
    let row = view().app_class(tw("flex h-full w-max min-w-full items-center text-xs"));
    let last = crumbs.len().saturating_sub(1);
    row.children(crumbs.into_iter().enumerate().map(|(index, crumb)| {
        let is_current =
            crumb.path == current || (crumb.kind == CrumbKind::Project && current.is_empty());
        let navigate = navigate.clone();
        let open_file = open_file.clone();
        let path = crumb.path.clone();
        let is_file = crumb.kind == CrumbKind::File;
        view()
            .app_class(tw("flex items-center"))
            .child(
                nsh_base::button()
                    .accessibility_label(Some(SharedString::from(crumb.label.clone())))
                    .on_press(move || {
                        if is_file {
                            open_file(path.clone())
                        } else {
                            navigate(path.clone())
                        }
                    })
                    .app_class(tw(&cn([
                        Some("rounded-md px-1 py-0.5 hover:bg-accent hover:text-foreground"),
                        Some(if is_current {
                            "font-medium text-foreground"
                        } else {
                            "text-muted-foreground"
                        }),
                    ])))
                    .child(text(crumb.label.clone()).app_class(tw("truncate"))),
            )
            .child((index < last).then(|| {
                match &menus {
                    Some(menus) => {
                        folder_contents_menu(menus.clone(), crumb.label.clone(), crumb.path.clone())
                            .into_element()
                    }
                    // Host paths outside the workspace have no contents menus.
                    None => icon_with_class(
                        Icon::ChevronRight,
                        "mx-1 size-3.5 shrink-0 text-muted-foreground/60",
                    )
                    .into_element(),
                }
            }))
            .into_element()
    }))
}

/// What a crumb's contents menu reads and opens.
#[derive(Clone)]
struct CrumbMenus {
    files: FilesRuntime,
    environment: EnvironmentId,
    cwd: String,
    project_name: String,
    current_file: String,
    open_file: Rc<dyn Fn(String)>,
}

/// FileBreadcrumbs.tsx `FolderContentsMenu`: the chevron after a crumb lists that folder,
/// browses its subfolders in place and opens a file. Each open reads the crumb's folder anew.
fn folder_contents_menu(menus: CrumbMenus, label: String, root: String) -> impl IntoElement {
    use crate::ui::menu::{self, ItemOptions, MenuOptions};
    use t3_client::workspace::project_files::breadcrumb_menu::{
        FolderEntries, FolderMenuRow, folder_menu_rows,
    };
    let owner = crate::runtime::tasks::TaskOwner::here();
    let open = signal(false);
    let directory = signal(root.clone());
    let entries = signal_with(FolderEntries::default(), SignalEquals::Never);
    let generation = Rc::new(std::cell::Cell::new(0_u64));
    // `refresh` keeps what the folder showed (TS: the query's previous data stays while it reruns).
    let load: Rc<dyn Fn(String, bool)> = {
        let menus = menus.clone();
        Rc::new(move |folder: String, refresh: bool| {
            let id = generation.get() + 1;
            generation.set(id);
            entries.update(|state| {
                if !refresh {
                    *state = FolderEntries::default();
                }
                state.pending = true;
            });
            let read = menus
                .files
                .0
                .folder_entries(&menus.environment, &menus.cwd, &folder);
            let generation = generation.clone();
            owner.spawn(async move {
                let result = read.await;
                if generation.get() != id {
                    return;
                }
                entries.update(|state| {
                    state.pending = false;
                    match result {
                        Ok(data) => {
                            state.data = Some(data);
                            state.error = None;
                        }
                        Err(problem) => state.error = Some(problem),
                    }
                });
            });
        })
    };
    {
        let load = load.clone();
        let root = root.clone();
        effect(move || {
            if open.get() {
                untracked(|| {
                    directory.set(root.clone());
                    load(root.clone(), false);
                });
            }
        });
    }
    let browse = {
        let load = load.clone();
        Rc::new(move |folder: String| {
            directory.set(folder.clone());
            load(folder, false);
        })
    };
    let popup = menu::menu_popup_with(move || {
        let menus = menus.clone();
        let root = root.clone();
        let load = load.clone();
        let browse = browse.clone();
        view().child(dynamic(move || {
            let folder = directory.get();
            let rows = entries.with(|state| folder_menu_rows(state, &folder, &root, &menus.project_name));
            let menus = menus.clone();
            let load = load.clone();
            let browse = browse.clone();
            Some(untracked(move || {
                let stay = ItemOptions {
                    close_on_select: false,
                    ..ItemOptions::default()
                };
                let disabled = ItemOptions {
                    disabled: true.into(),
                    ..ItemOptions::default()
                };
                let row = |icon: Icon, label: String, trailing: Option<Icon>| {
                    view()
                        .app_class(tw("flex min-w-0 flex-1 items-center gap-2"))
                        .child(icon_with_class(icon, "size-3.5 shrink-0"))
                        .child(text(label).app_class(tw("min-w-0 flex-1 truncate")))
                        .child(trailing.map(|icon| icon_with_class(icon, "size-3.5 shrink-0")))
                };
                view().children(rows.into_iter().map(move |item| {
                    let retry = {
                        let load = load.clone();
                        let folder = folder.clone();
                        move || load(folder.clone(), true)
                    };
                    match item {
                        FolderMenuRow::Back { parent, label } => {
                            let browse = browse.clone();
                            let caption = tr("Back to {label}", &[("label", Value::Text(label))]);
                            view()
                                .child(menu::menu_item(
                                    caption.clone(),
                                    stay,
                                    row(Icon::ArrowLeft, caption, None),
                                    move || browse(parent.clone()),
                                ))
                                .child(menu::menu_separator())
                                .into_element()
                        }
                        FolderMenuRow::Loading => menu::menu_item(
                            t("Loading folder…"),
                            disabled,
                            row(Icon::LoaderCircle, t("Loading folder…"), None),
                            || {},
                        )
                        .into_element(),
                        FolderMenuRow::Retry => menu::menu_item(
                            t("Retry loading folder"),
                            stay,
                            row(Icon::RefreshCw, t("Retry loading folder"), None),
                            retry,
                        )
                        .into_element(),
                        FolderMenuRow::Unavailable => menu::menu_item(
                            t("This folder is no longer available."),
                            disabled,
                            text(t("This folder is no longer available.")),
                            || {},
                        )
                        .into_element(),
                        FolderMenuRow::Empty { partial } => {
                            let message = if partial {
                                t("No entries from this folder are available in the partial workspace index.")
                            } else {
                                t("This folder is empty.")
                            };
                            menu::menu_item(message.clone(), disabled, text(message), || {}).into_element()
                        }
                        FolderMenuRow::Entry(child) if child.directory => {
                            let browse = browse.clone();
                            let path = child.path.clone();
                            menu::menu_item(
                                child.label.clone(),
                                stay,
                                row(Icon::Folder, child.label, Some(Icon::ChevronRight)),
                                move || browse(path.clone()),
                            )
                            .into_element()
                        }
                        FolderMenuRow::Entry(child) => {
                            let open_file = menus.open_file.clone();
                            let path = child.path.clone();
                            let current = child.path == menus.current_file;
                            view()
                                .app_class(tw(if current { "font-medium" } else { "" }))
                                .child(menu::menu_item(
                                    child.label.clone(),
                                    ItemOptions::default(),
                                    row(Icon::File, child.label, current.then_some(Icon::Check)),
                                    move || open_file(path.clone()),
                                ))
                                .into_element()
                        }
                        FolderMenuRow::RefreshFailed => view()
                            .child(menu::menu_separator())
                            .child(menu::menu_item(
                                t("Refresh failed. Retry"),
                                stay,
                                row(Icon::RefreshCw, t("Refresh failed. Retry"), None),
                                retry,
                            ))
                            .into_element(),
                        FolderMenuRow::Truncated => view()
                            .child(menu::menu_separator())
                            .child(menu::menu_item(
                                t("Some workspace entries are not shown."),
                                disabled,
                                text(t("Some workspace entries are not shown.")),
                                || {},
                            ))
                            .into_element(),
                    }
                }))
            }))
        }))
    });
    menu::menu(
        menu::menu_trigger(
            tr("Browse {label}", &[("label", Value::Text(label))]),
            || false,
            view()
                .app_class(tw("relative mx-0.5 flex h-5 w-4 shrink-0 items-center justify-center rounded-sm text-muted-foreground/60 hover:bg-accent hover:text-foreground"))
                .child(icon_with_class(Icon::ChevronRight, "size-3.5")),
        ),
        MenuOptions {
            open: Some(open),
            side: Placement::Bottom,
            align: Align::Start,
            ..MenuOptions::default()
        },
        popup,
    )
}

/// Lines per code chunk, as TL-BLOCKS-1 splits fences.
const CHUNK_LINES: usize = 40;
/// `code_chunk_row`'s padding above a file's first chunk and below its last (0.8rem).
const CHUNK_EDGE_PADDING: f32 = 12.8;

/// Splits `text` into the tokenizer's chunks once per read (never per frame).
pub fn file_code_chunks(language: &str, text: &str) -> Vec<CodeChunk> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut line = 1;
    while start < text.len() || chunks.is_empty() {
        let mut end = start;
        let mut lines = 0;
        while end < text.len() && lines < CHUNK_LINES {
            end = text[end..].find('\n').map_or(text.len(), |i| end + i + 1);
            lines += 1;
        }
        chunks.push(CodeChunk {
            language: Some(language.to_owned()),
            meta: None,
            text: text[start..end].to_owned(),
            start_line: line,
            first: start == 0,
            last: end >= text.len(),
            value_bytes: start..end,
        });
        line += lines;
        if end == start {
            break;
        }
        start = end;
    }
    chunks
}

/// Port of ReadOnlySourcePreview: virtualised chunks through TL-BLOCKS-2's shared tokenizer
/// queue (one chunk per frame, visible chunks first), so a 1 MB file paints at once in plain text
/// and colours as the queue reaches it.
pub(super) fn read_only_source_preview(
    name: String,
    data: Shared<t3_contracts::project::ProjectReadFileResult>,
    wrapped: Memo<bool>,
    reveal: Memo<Option<(i64, u64)>>,
) -> impl IntoElement {
    let language = preview::file_highlight_language(&name);
    let chunks = Rc::new(file_code_chunks(&language, &data.0.contents));
    let state = CodeHighlightState::new();
    for chunk in chunks.iter() {
        state.upsert(chunk, false);
    }
    let count = chunks.len();
    // Each request mounts new rows that open at the line's chunk: a scroll sent to a list nothing
    // else lays out (one made as it mounts, or one already shown) is dropped. The chunks and their
    // colours are kept.
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(each(
            move || vec![reveal.get()],
            |reveal| *reveal,
            move |reveal, _| {
                // The chunk holding the line, and the line's place in it (0-based).
                let target = reveal.get_untracked().map(|(line, _)| {
                    let line = line_number(preview::clamp_file_line(&data.0.contents, line)) - 1;
                    let index = (line / CHUNK_LINES).min(count.saturating_sub(1));
                    (index, line - index * CHUNK_LINES)
                });
                let list = element_ref();
                let viewport = signal(None::<f32>);
                // The target chunk's top padding and the height of one of its lines.
                let line_box = signal(None::<(f32, f32)>);
                if let Some((index, within)) = target {
                    // fileLineReveal's centred scroll, once both are laid out. The list opens at
                    // the chunk first, so the chunk is laid out to be measured.
                    let centred = Rc::new(std::cell::Cell::new(false));
                    effect(move || {
                        let (Some(viewport), Some((top, line))) = (viewport.get(), line_box.get())
                        else {
                            return;
                        };
                        if centred.replace(true) {
                            return;
                        }
                        let offset = (viewport - line) / 2.0 - top - within as f32 * line;
                        list.scroll_to_index(index as u32, Percentage(0.0), px(offset), false);
                    });
                }
                let chunks = chunks.clone();
                let state = state.clone();
                let mut rows = virtual_list(count, move |at| {
                    let chunks = chunks.clone();
                    let chunk = computed(move || chunks.get(at.index()).cloned());
                    let highlighted = highlighted_chunk(chunk, computed(|| false), state.clone());
                    view()
                        .on_layout(move |bounds: &Bounds<Points>| {
                            if target.is_none_or(|(index, _)| index != at.index()) {
                                return;
                            }
                            let Some(chunk) = chunk.get_untracked() else {
                                return;
                            };
                            let lines = chunk.text.lines().count().max(1) as f32;
                            let top = if chunk.first { CHUNK_EDGE_PADDING } else { 0.0 };
                            let bottom = if chunk.last { CHUNK_EDGE_PADDING } else { 0.0 };
                            let line = (bounds.size.height.0 - top - bottom) / lines;
                            if line > 0.0 {
                                line_box.set(Some((top, line)));
                            }
                        })
                        .child(code_chunk_row(chunk, highlighted, wrapped))
                });
                if let Some((index, _)) = target {
                    rows = rows.initial_scroll_index(index);
                }
                rows.element_ref(&list)
                    .test_id("source-rows")
                    .on_layout(move |bounds: &Bounds<Points>| {
                        viewport.set(Some(bounds.size.height.0));
                    })
                    .app_class(tw("min-h-0 flex-1 bg-(--code-background)"))
            },
        ))
}

/// WorkspaceLargeTextPreview's resource: the file as a download, so the route never renders it.
fn large_text_resource(thread: &t3_client::types::ThreadId, absolute: &str) -> AssetResource {
    AssetResource::MediaFile {
        thread_id: thread.clone(),
        path: TrimmedNonEmptyString(absolute.to_owned()),
        disposition: Some(t3_contracts::assets::DownloadDisposition::Attachment),
        host_only: None,
    }
}

struct LargeTextPreview {
    viewer: FileViewerRuntime,
    environment: EnvironmentId,
    resource: AssetResource,
    revision: Option<String>,
    delimiter: Option<char>,
    wrapped: Memo<bool>,
    reveal: Memo<Option<(i64, u64)>>,
}

/// FilePreviewPanel's `showError`: a failed read of the whole file.
fn report_read_failure(message: String) {
    crate::ui::toast::toast_manager().add(crate::ui::toast::ToastOptions {
        variant: crate::ui::toast::Variant::Error,
        title: Text::from("Could not read file"),
        description: Some(Text::content(message)),
        ..Default::default()
    });
}

/// Port of FilePreviewPanel.tsx `WorkspaceLargeTextPreview`: "Full file" with Copy contents
/// over LargeTextViewer. Try again mints a new URL and reads the file anew.
fn workspace_large_text_preview(preview: LargeTextPreview) -> impl IntoElement {
    let LargeTextPreview {
        viewer,
        environment,
        resource,
        revision,
        delimiter,
        wrapped,
        reveal,
    } = preview;
    let owner = crate::runtime::tasks::TaskOwner::here();
    let attempt = signal(0_u64);
    let current: Rc<std::cell::RefCell<Option<LargeText>>> = Rc::default();
    let copied = signal(false);
    let copy: Rc<dyn Fn()> = {
        let current = current.clone();
        Rc::new(move || {
            let Some(text) = current.borrow().clone() else {
                report_read_failure(t(large_text::messages::UNAVAILABLE));
                return;
            };
            let copy = text.copy();
            owner.spawn(async move {
                match copy.await {
                    Ok(contents) => {
                        set_clipboard(contents);
                        copied.try_set(true);
                    }
                    Err(message) => report_read_failure(t(&message)),
                }
            });
        })
    };
    let copy_button = |pressed: bool| {
        let copy = copy.clone();
        view()
            .app_class(move || {
                Some(tw(if copied.get() == pressed {
                    "inline-flex shrink-0"
                } else {
                    "hidden"
                }))
            })
            .child(file_surface_button(
                if pressed {
                    t("Copied")
                } else {
                    t("Copy contents")
                },
                if pressed { Icon::Check } else { Icon::Copy },
                || false,
                move || copy(),
            ))
    };
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(
            view()
                .app_class(tw(FILE_SURFACE_SUBHEADER_CLASS))
                .child(
                    text(t("Full file"))
                        .app_class(tw("min-w-0 flex-1 text-xs text-muted-foreground")),
                )
                .child(copy_button(false))
                .child(copy_button(true)),
        )
        .child(dynamic(move || {
            attempt.get();
            let large = LargeText::new(delimiter);
            *current.borrow_mut() = Some(large.clone());
            let fetch = viewer
                .0
                .asset_ranges(&environment, resource.clone(), revision.clone());
            let retry: Rc<dyn Fn()> = Rc::new(move || attempt.update(|n| *n += 1));
            Some(untracked(|| {
                large_text_viewer(large, fetch, delimiter, wrapped, reveal, retry).into_element()
            }))
        }))
}

/// Pages kept at once (LargeTextViewer keeps 12, the first always among them).
const KEPT_PAGES: usize = 12;

struct Page {
    /// Rows indexed when the page was read; a page read mid-load is read again as rows arrive.
    indexed: usize,
    rows: Rc<Vec<Vec<String>>>,
}

#[derive(Default)]
struct Pages {
    read: std::collections::BTreeMap<usize, Page>,
    order: Vec<usize>,
    pending: std::collections::BTreeSet<usize>,
}

impl Pages {
    fn current(&self, page: usize, indexed: usize) -> bool {
        let wanted = indexed.min((page + 1) * large_text::PREVIEW_PAGE_ROWS);
        self.read
            .get(&page)
            .is_some_and(|read| read.indexed.min(wanted) >= wanted)
    }

    fn keep(&mut self, page: usize, read: Page) {
        self.read.insert(page, read);
        self.order.retain(|kept| *kept != page);
        self.order.push(page);
        while self.read.len() > KEPT_PAGES {
            let Some(at) = self.order.iter().position(|kept| *kept != 0) else {
                break;
            };
            let evicted = self.order.remove(at);
            self.read.remove(&evicted);
        }
    }

    fn row(&self, index: usize) -> Option<Vec<String>> {
        let page = self.read.get(&(index / large_text::PREVIEW_PAGE_ROWS))?;
        page.rows
            .get(index % large_text::PREVIEW_PAGE_ROWS)
            .cloned()
    }
}

fn count_label(count: usize, one: &str, many: &str) -> String {
    let formatted = crate::i18n::formats().decimal(count as f64);
    tr(
        if count == 1 { one } else { many },
        &[("count", Value::Text(formatted))],
    )
}

/// FileSurfaceFailure with its Try again (`role="alert"`).
pub(super) fn file_surface_failure(message: String, retry: Rc<dyn Fn()>) -> impl IntoElement {
    view()
        .role(AccessibilityRole::Alert)
        .app_class(tw("flex min-h-0 flex-1 flex-col items-center justify-center gap-3 px-6 text-center text-xs leading-relaxed"))
        .child(text(message).app_class(tw("text-destructive")))
        .child(button(
            ButtonContent::Label(t("Try again")),
            ButtonVariant::Outline,
            ButtonSize::Xs,
            || false,
            move || retry(),
        ))
}

fn file_surface_notice(message: String) -> impl IntoElement {
    view()
        .app_class(tw("shrink-0 border-b border-warning/20 bg-warning-surface px-3 py-1.5 text-2xs text-warning-foreground"))
        .child(text(message))
}

/// Port of LargeTextViewer.tsx: the row count and size, "Loading the rest of the file…" while
/// ranges arrive, and the rows a page at a time. Pages are read in a task, as the worker answers
/// `page` messages, and at most [`KEPT_PAGES`] are kept.
fn large_text_viewer(
    large: LargeText,
    fetch: RangeFetch,
    delimiter: Option<char>,
    wrapped: Memo<bool>,
    reveal: Memo<Option<(i64, u64)>>,
    retry: Rc<dyn Fn()>,
) -> impl IntoElement {
    let owner = crate::runtime::tasks::TaskOwner::here();
    let state = signal(large.view());
    {
        let mut changes = large.changes();
        let large = large.clone();
        watch(async move {
            while changes.next().await.is_some() {
                if !state.try_set(large.view()) {
                    return;
                }
            }
        });
    }
    // The worker's `open`, ended with the viewer.
    watch(large.load(fetch));
    let page_error = signal(None::<String>);
    let pages: Rc<std::cell::RefCell<Pages>> = Rc::default();
    let pages_read = signal(0_u64);
    let request: Rc<dyn Fn(usize)> = {
        let pages = pages.clone();
        let large = large.clone();
        Rc::new(move |page: usize| {
            let indexed = state.with_untracked(|s| s.meta.map_or(0, |m| m.count));
            {
                let mut kept = pages.borrow_mut();
                if kept.current(page, indexed) || !kept.pending.insert(page) {
                    return;
                }
            }
            let pages = pages.clone();
            let large = large.clone();
            owner.spawn(async move {
                let result = large.page(page);
                pages.borrow_mut().pending.remove(&page);
                match result {
                    None => {}
                    Some(Ok(rows)) => {
                        pages.borrow_mut().keep(
                            page,
                            Page {
                                indexed,
                                rows: Rc::new(rows),
                            },
                        );
                        pages_read.update(|n| *n += 1);
                    }
                    Some(Err(message)) => {
                        page_error.try_set(Some(message));
                    }
                }
            });
        })
    };
    let meta = computed(move || state.with(|s| s.meta));
    // Page 0 is drawn first and holds a table's header.
    {
        let request = request.clone();
        effect(move || {
            if meta.get().is_some_and(|m| m.count > 0) {
                untracked(|| request(0));
            }
        });
    }
    let error = computed(move || page_error.get().or_else(|| state.with(|s| s.error.clone())));
    let first_page = {
        let pages = pages.clone();
        computed(move || {
            pages_read.get();
            pages.borrow().read.contains_key(&0)
        })
    };
    let has_rows = computed(move || meta.get().map(|m| m.count > 0));
    let ready = computed(move || match has_rows.get() {
        None => false,
        Some(rows) => !rows || first_page.get(),
    });
    view()
        .app_class(tw("relative flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            if let Some(message) = error.get() {
                let retry = retry.clone();
                return Some(untracked(|| {
                    file_surface_failure(t(&message), retry).into_element()
                }));
            }
            if !ready.get() {
                return Some(untracked(|| file_surface_loading().into_element()));
            }
            let has_rows = has_rows.get()?;
            let pages = pages.clone();
            let request = request.clone();
            Some(untracked(move || {
                let status = text(move || {
                    let Some(meta) = meta.get() else {
                        return String::new();
                    };
                    let counts = if delimiter.is_some() {
                        format!(
                            "{} · {}",
                            count_label(meta.count.saturating_sub(1), "{count} row", "{count} rows"),
                            count_label(if meta.count > 0 { meta.columns } else { 0 }, "{count} column", "{count} columns")
                        )
                    } else {
                        count_label(meta.count, "{count} line", "{count} lines")
                    };
                    let size = if !meta.complete {
                        t("Indexing…")
                    } else if meta.size_bytes == 0 {
                        t("0 bytes")
                    } else {
                        t3_client::services::assets::format_attachment_size(meta.size_bytes)
                    };
                    format!("{counts} · {size}")
                })
                .app_class(tw("flex min-h-10 shrink-0 flex-wrap items-center gap-x-1 border-b border-border/60 px-3 py-2 text-xs text-muted-foreground tabular-nums"));
                view()
                    .app_class(tw("relative flex min-h-0 flex-1 flex-col"))
                    .child(status)
                    .child(when(
                        move || meta.get().is_some_and(|m| m.columns >= large_text::LARGE_TEXT_MAX_COLUMNS),
                        || file_surface_notice(t("Showing the first 1,024 columns. Source retains every column.")),
                    ))
                    .child((has_rows && delimiter.is_some()).then(|| large_text_header(meta, pages.clone(), pages_read)))
                    .child(if has_rows {
                        // LargeTextViewer hands VirtualTablePreview `revealLine` only once
                        // indexing is complete; a jump made earlier would land on the last row
                        // indexed so far.
                        let target = computed(move || {
                            reveal
                                .get()
                                .zip(meta.get().filter(|m| m.complete && m.count > 0))
                                .map(|((line, request), meta)| {
                                    let row = (line_number(line) - 1).min(meta.count - 1);
                                    let row = if delimiter.is_some() { row.saturating_sub(1) } else { row };
                                    (row, request)
                                })
                        });
                        // Each target mounts new rows scrolled to it: a scroll sent to a list
                        // nothing else lays out is dropped, and a list kept in place by its
                        // region ignores a new initial index. The rows read the pages already
                        // kept, so a reveal in the open file reads no range again.
                        view()
                            .app_class(tw("flex min-h-0 flex-1 flex-col"))
                            .child(each(
                                move || vec![target.get()],
                                |target| *target,
                                move |target, _| {
                                    let mut rows = large_text_rows(
                                        meta,
                                        pages.clone(),
                                        pages_read,
                                        request.clone(),
                                        delimiter,
                                        wrapped,
                                    );
                                    if let Some((row, _)) = target.get_untracked() {
                                        rows = rows.initial_scroll_index(row);
                                    }
                                    rows.test_id("large-text-rows")
                                        .app_class(tw("min-h-0 flex-1 bg-(--code-background) text-xs"))
                                },
                            ))
                            .into_element()
                    } else {
                        view()
                            .app_class(tw("flex flex-1 items-center justify-center p-6 text-xs text-muted-foreground"))
                            .child(text(t("This file is empty.")))
                            .into_element()
                    })
                    .child(when(
                        move || meta.get().is_some_and(|m| !m.complete),
                        || {
                            view()
                                .app_class(tw("pointer-events-none absolute inset-x-0 bottom-0 z-20"))
                                .child(file_surface_notice(t("Loading the rest of the file…")))
                        },
                    ))
                    .into_element()
            }))
        }))
}

/// VirtualTablePreview's sticky header: the table's first record.
fn large_text_header(
    meta: Memo<Option<large_text::Meta>>,
    pages: Rc<std::cell::RefCell<Pages>>,
    pages_read: Signal<u64>,
) -> impl IntoElement {
    let header = computed(move || {
        pages_read.get();
        pages.borrow().row(0).unwrap_or_default()
    });
    view()
        .app_class(tw("relative z-10 flex min-h-[29px] shrink-0 border-b border-border bg-muted/60 text-xs font-medium"))
        .child(view().app_class(tw("w-14 shrink-0 border-r border-border bg-background")))
        .child(dynamic(move || {
            let header = header.get();
            let columns = meta.get().map_or(0, |m| m.columns);
            Some(untracked(|| {
                view()
                    .app_class(tw("flex min-w-0"))
                    .children((0..columns).map(|column| {
                        text(header.get(column).cloned().unwrap_or_else(|| file_formats::column_label(column)))
                            .w(px(160.0))
                            .app_class(tw("shrink-0 truncate border-r border-border/40 px-3 py-1.5"))
                            .into_element()
                    }))
                    .into_element()
            }))
        }))
}

/// VirtualTablePreview's rows: numbered source lines, or a table under its first record. All
/// columns are drawn; VirtualTablePreview's column virtualisation is not ported yet.
fn large_text_rows(
    meta: Memo<Option<large_text::Meta>>,
    pages: Rc<std::cell::RefCell<Pages>>,
    pages_read: Signal<u64>,
    request: Rc<dyn Fn(usize)>,
    delimiter: Option<char>,
    wrapped: Memo<bool>,
) -> VirtualList {
    let table = delimiter.is_some();
    let count = computed(move || {
        let count = meta.get().map_or(0, |m| m.count);
        if table {
            count.saturating_sub(1)
        } else {
            count
        }
    });
    let columns = computed(move || meta.get().map_or(1, |m| m.columns.max(1)));
    virtual_list(count, move |at| {
        // A cell shows other rows as the list recycles it: everything reads its position.
        let index = computed(move || at.index() + usize::from(table));
        {
            let request = request.clone();
            effect(move || {
                let page = index.get() / large_text::PREVIEW_PAGE_ROWS;
                let _ = (meta.get(), pages_read.get());
                untracked(|| request(page));
            });
        }
        let row = {
            let pages = pages.clone();
            computed(move || {
                pages_read.get();
                pages.borrow().row(index.get())
            })
        };
        let number = text(move || {
            crate::i18n::formats().decimal(index.get() as f64 + f64::from(u8::from(!table)))
        })
            .app_class(tw("w-14 shrink-0 select-none border-r border-border bg-background px-2 py-0.5 text-right text-muted-foreground tabular-nums"));
        let cells = dynamic(move || {
            let cells = row.get().unwrap_or_default();
            // A record found later can widen the table: rows already drawn take its columns too.
            let columns = if table { columns.get() } else { 1 };
            Some(untracked(|| {
                if table {
                    view()
                        .app_class(tw("flex min-w-0"))
                        .children((0..columns).map(|column| {
                            text(cells.get(column).cloned().unwrap_or_default())
                                .w(px(160.0))
                                .app_class(tw(
                                    "shrink-0 truncate border-r border-border/40 px-3 py-0.5",
                                ))
                                .into_element()
                        }))
                        .into_element()
                } else {
                    let line = cells.into_iter().next().unwrap_or_default();
                    text(line)
                        .select_text()
                        // NSH preserves spaces by default; only its normal/nowrap classes
                        // control wrapping, as in the highlighted code lines.
                        .app_class(move || {
                            Some(tw(if wrapped.get() {
                                "min-w-0 flex-1 whitespace-normal px-3 py-0.5 font-mono"
                            } else {
                                "min-w-0 flex-1 overflow-hidden whitespace-nowrap px-3 py-0.5 font-mono"
                            }))
                        })
                        .into_element()
                }
            }))
        });
        view()
            .app_class(tw("flex min-h-6 border-b border-border/30"))
            .child(number)
            .child(cells)
    })
}

/// Port of WorkspaceImagePreview and PreviewImageContent: the signed workspace URL, re-minted
/// per workspace mutation, with fit, zoom and actual size.
/// AttachmentFilePreview's header and the extended formats shared with workspace files.
fn attachment_file_preview(
    viewer: FileViewerRuntime,
    environment: EnvironmentId,
    attachment: ChatFileAttachment,
    visible: Memo<bool>,
) -> impl IntoElement {
    attachment_preview_content(viewer, environment, attachment, visible, "Attachment")
}

/// Supplies the live draft's bytes when the chosen format requests them with its read limit.
pub type StagedAssetRead = Rc<dyn Fn(usize) -> Result<Vec<u8>, AssetReadError>>;

struct StagedFileViewer(StagedAssetRead);

struct MissingWorkspaceFile;

impl FileReadHandle for MissingWorkspaceFile {
    fn view(&self) -> FileReadView {
        FileReadView {
            missing: true,
            ..Default::default()
        }
    }

    fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::empty().boxed_local()
    }

    fn refresh(&self) {}

    fn observe_mutation(&self, _: Option<&str>) {}
}

impl FileViewerService for StagedFileViewer {
    fn workspace(&self, _: &ThreadKey) -> Option<FilesWorkspace> {
        None
    }

    fn workspace_mutation(&self, _: &ThreadKey) -> Option<String> {
        None
    }

    fn can_write(&self, _: &EnvironmentId) -> bool {
        false
    }

    fn read(&self, _: &EnvironmentId, _: &str, _: &str) -> Rc<dyn FileReadHandle> {
        Rc::new(MissingWorkspaceFile)
    }

    fn asset_bytes(
        &self,
        _: &EnvironmentId,
        _: AssetResource,
        limit: usize,
        _: Option<String>,
    ) -> LocalBoxFuture<'static, Result<Vec<u8>, AssetReadError>> {
        let read = self.0.clone();
        async move {
            let bytes = read(limit)?;
            if bytes.len() > limit {
                return Err(AssetReadError::TooLarge);
            }
            Ok(bytes)
        }
        .boxed_local()
    }
}

/// ComposerAttachmentStrip's draft preview for bytes already in the composer.
pub fn staged_attachment_file_preview(
    environment: EnvironmentId,
    attachment: ChatFileAttachment,
    read: StagedAssetRead,
    visible: Memo<bool>,
) -> AnyElement {
    let viewer = FileViewerRuntime(Rc::new(StagedFileViewer(read)));
    attachment_preview_content(viewer, environment, attachment, visible, "Draft").into_element()
}

fn attachment_preview_content(
    viewer: FileViewerRuntime,
    environment: EnvironmentId,
    attachment: ChatFileAttachment,
    visible: Memo<bool>,
    origin: &'static str,
) -> impl IntoElement {
    let ChatFileAttachment {
        id,
        name,
        mime_type,
        size_bytes,
        ..
    } = attachment;
    // AttachmentFilePreview's `documentKey` for a sent PDF.
    let position = format!("{}:{}", environment.0, id);
    let asset = PreviewAsset {
        viewer,
        environment,
        resource: AssetResource::Attachment {
            attachment_id: TrimmedNonEmptyString(id),
            file_name: Some(TrimmedNonEmptyString(name.clone())),
            mime_type: Some(TrimmedNonEmptyString(mime_type.clone())),
            disposition: Some(t3_contracts::assets::AssetDisposition::Inline),
            render_intent: None,
        },
        revision: None,
    };
    let body = match attachment_preview(&name, &mime_type) {
        Some(AttachmentPreview::Raster) => file_formats::image_preview(asset, name.clone(), None),
        Some(AttachmentPreview::Notebook) => {
            file_formats::notebook_asset_preview(asset).into_element()
        }
        Some(AttachmentPreview::Binary(kind)) => {
            file_formats::binary_preview(asset, name.clone(), kind).into_element()
        }
        Some(AttachmentPreview::Font) => file_formats::font_preview(asset).into_element(),
        Some(AttachmentPreview::Pdf) => {
            file_formats::pdf_preview(asset, name.clone(), Some(position)).into_element()
        }
        Some(AttachmentPreview::Office(office)) => match file_formats::OfficeKind::of(office) {
            Some(kind) => file_formats::office_preview(asset, kind).into_element(),
            None => file_formats::no_preview(t("Open it in an app that supports this format."))
                .into_element(),
        },
        Some(AttachmentPreview::Table(delimiter)) => file_formats::text_attachment_preview(
            asset,
            name.clone(),
            file_formats::TextAttachment::Table(delimiter),
        )
        .into_element(),
        Some(AttachmentPreview::Mermaid) => file_formats::text_attachment_preview(
            asset,
            name.clone(),
            file_formats::TextAttachment::Mermaid,
        )
        .into_element(),
        Some(format @ (AttachmentPreview::Audio | AttachmentPreview::Video)) => {
            let kind = if matches!(format, AttachmentPreview::Audio) {
                PlaybackKind::Audio
            } else {
                PlaybackKind::Video
            };
            file_formats::playback_preview(asset, kind, name.clone(), visible, None)
        }
        None => file_formats::no_preview(t("Open it in an app that supports this format."))
            .into_element(),
    };
    view()
        .app_class(tw(
            "flex min-h-0 flex-1 flex-col overflow-hidden bg-background",
        ))
        .child(
            view().app_class(tw(FILE_SURFACE_SUBHEADER_CLASS)).child(
                view()
                    .app_class(tw("flex min-w-0 flex-1 items-center text-xs"))
                    .child(text(t(origin)).app_class(tw("shrink-0 px-0.5 text-muted-foreground")))
                    .child(icon_with_class(
                        Icon::ChevronRight,
                        "mx-1 size-3.5 shrink-0 text-muted-foreground/60",
                    ))
                    .child(
                        text(name)
                            .app_class(tw("min-w-0 truncate px-0.5 font-medium text-foreground")),
                    )
                    .child((size_bytes > 0).then(|| {
                        text(t3_client::services::assets::format_attachment_size(
                            size_bytes,
                        ))
                        .app_class(tw("ml-2 shrink-0 text-muted-foreground"))
                    })),
            ),
        )
        .child(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cover_the_text_in_forty_line_pieces() {
        let text: String = (1..=85).map(|i| format!("line {i}\n")).collect();
        let chunks = file_code_chunks("rs", &text);
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks.iter().map(|c| c.start_line).collect::<Vec<_>>(),
            [1, 41, 81]
        );
        assert!(chunks[0].first && chunks[2].last && !chunks[1].first);
        assert_eq!(
            chunks.iter().map(|c| c.text.as_str()).collect::<String>(),
            text
        );
        assert_eq!(
            file_code_chunks("rs", "").len(),
            1,
            "an empty file still shows one row"
        );
    }
}

#[cfg(test)]
mod large_text_page_tests {
    use super::*;

    /// A page of `rows` read while `indexed` rows of the file were indexed.
    fn page(rows: usize, indexed: usize) -> Page {
        Page {
            indexed,
            rows: Rc::new(vec![vec![String::new()]; rows]),
        }
    }

    #[test]
    fn at_most_twelve_pages_are_kept_and_the_first_stays() {
        let mut pages = Pages::default();
        for at in 0..40 {
            pages.keep(
                at,
                page(
                    large_text::PREVIEW_PAGE_ROWS,
                    40 * large_text::PREVIEW_PAGE_ROWS,
                ),
            );
        }
        assert_eq!(pages.read.len(), KEPT_PAGES);
        assert!(pages.read.contains_key(&0), "the header page stays");
        assert!(pages.read.contains_key(&39) && !pages.read.contains_key(&1));
    }

    #[test]
    fn a_page_read_mid_load_is_read_again_once_more_rows_are_indexed() {
        let mut pages = Pages::default();
        pages.keep(0, page(10, 10));
        assert!(pages.current(0, 10));
        assert!(!pages.current(0, 40), "rows 10 to 31 arrived since");
        pages.keep(1, page(32, 64));
        assert!(pages.current(1, 5_000), "a whole page needs no second read");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tab_tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};

    struct Workspace;
    impl FileViewerService for Workspace {
        fn workspace(&self, _: &ThreadKey) -> Option<FilesWorkspace> {
            Some(FilesWorkspace {
                cwd: "/repo".into(),
                project_name: "Proj".into(),
            })
        }
        fn workspace_mutation(&self, _: &ThreadKey) -> Option<String> {
            None
        }
        fn can_write(&self, _: &EnvironmentId) -> bool {
            false
        }
        fn read(&self, _: &EnvironmentId, _: &str, _: &str) -> Rc<dyn FileReadHandle> {
            Rc::new(MissingWorkspaceFile)
        }
        fn asset_bytes(
            &self,
            _: &EnvironmentId,
            _: AssetResource,
            _: usize,
            _: Option<String>,
        ) -> LocalBoxFuture<'static, Result<Vec<u8>, AssetReadError>> {
            futures::future::ready(Err(AssetReadError::Unavailable)).boxed_local()
        }
    }

    /// Files the connection may not read: the surface draws its access notice and no tree.
    struct NoAccess;
    impl super::super::files_tree::FilesService for NoAccess {
        fn tree(
            &self,
            _: &EnvironmentId,
            _: &str,
            _: bool,
        ) -> Rc<dyn super::super::files_tree::FileTreeHandle> {
            unreachable!("a surface without file access builds no tree")
        }
        fn read_access(&self, _: &EnvironmentId) -> t3_client::services::filesystem::ReadAccess {
            t3_client::services::filesystem::ReadAccess {
                allowed: false,
                pending: false,
                error: None,
            }
        }
        fn access_changes(&self, _: &EnvironmentId) -> LocalBoxStream<'static, ()> {
            futures::stream::pending().boxed_local()
        }
        fn preference(
            &self,
            _: &'static str,
        ) -> LocalBoxFuture<'static, Option<serde_json::Value>> {
            futures::future::ready(None).boxed_local()
        }
        fn set_preference(&self, _: &'static str, _: serde_json::Value) {}
    }

    #[component]
    fn FileTabs() -> impl IntoElement {
        provide_context(FileViewerRuntime(Rc::new(Workspace)));
        provide_context(FilesRuntime(Rc::new(NoAccess)));
        let host = PanelHost::new(super::super::PanelStore::default(), |_| {});
        let thread = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: t3_client::types::ThreadId("thread".into()),
        };
        host.apply(
            &thread,
            Action::OpenFile {
                path: "src/lib/main.rs".into(),
                line: None,
            },
        );
        let registry = super::super::PanelRegistry::new(vec![files_panel_registration(host)]);
        super::super::right_panel_tabs(host, thread, registry, view())
    }

    #[test]
    fn a_file_tab_is_named_by_its_file_and_copies_its_workspace_path() {
        let mut ui_sets = crate::registries();
        let mut fixtures = Registry::new();
        fixtures.register::<FileTabs>();
        ui_sets.push(fixtures);
        let mut app = nsh_testing::Headless::start(EngineConfig {
            ui_sets,
            viewport: size(px(900.0), px(600.0)),
            ..EngineConfig::new(Root::of::<FileTabs>())
        })
        .unwrap();
        app.first_render().unwrap();
        assert!(app.screen().shows("main.rs"), "the tab shows the file name");
        assert!(!app.screen().shows("src/lib/main.rs"));
        app.long_press("text:main.rs").unwrap();
        app.wait_for("role:menuitem[Copy path]").unwrap();
        app.press("role:menuitem[Copy path]").unwrap();
        assert_eq!(app.screen().clipboard(), Some("src/lib/main.rs"));
    }
}

#[cfg(test)]
mod staged_workspace_tests {
    use super::*;

    #[test]
    fn staged_viewer_reports_a_missing_workspace_file() {
        let viewer = StagedFileViewer(Rc::new(|_| Err(AssetReadError::Unavailable)));
        let handle = viewer.read(&EnvironmentId("env".into()), "/workspace", "data.csv");
        let result = handle.view();
        assert!(result.missing);
        assert!(!result.pending);
        assert!(result.data.is_none());
    }
}

#[cfg(test)]
mod line_number_tests {
    use super::line_number;

    #[test]
    fn a_requested_line_is_one_based_and_saturates() {
        assert_eq!(line_number(i64::MIN), 1);
        assert_eq!(line_number(0), 1);
        assert_eq!(line_number(7), 7);
        // `as usize` would wrap past u32::MAX where usize is 32 bits (wasm32).
        assert_eq!(
            line_number(i64::MAX),
            usize::try_from(i64::MAX).unwrap_or(usize::MAX)
        );
        assert_eq!(
            line_number(i64::from(u32::MAX) + 2),
            usize::try_from(i64::from(u32::MAX) + 2).unwrap_or(usize::MAX)
        );
    }
}
