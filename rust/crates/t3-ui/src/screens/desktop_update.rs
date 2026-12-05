//! The desktop app's own update: DesktopUpdateStatusIcon.tsx, desktopUpdate.toast.tsx and
//! SidebarUpdateReleaseNotes.tsx.
//!
//! The desktop shell owns the updater and provides a [`DesktopUpdateHandle`] above `App` (the
//! web's `window.desktopBridge` update methods). Without one (web, phone, a build without an
//! updater) nothing here shows, as the web shows nothing outside Electron.
//!
//! Release notes come from a remote release feed. The client bounds them
//! (`t3_client::view_logic::shell::release_notes`); this view parses each text with raw HTML off,
//! shows images as their alt text and links as their text, as TypeScript strips a note's links
//! (`apps/desktop/src/updates/releaseNotes.ts` `stripMarkup`). A note opens nothing: the desktop
//! opener also launches editor and app links, which a release feed must never reach. Only the
//! release's own GitHub page opens, from the link under it.

use std::rc::Rc;

use futures::future::LocalBoxFuture;
use nsh_base::text_view::{Block, Document, Inline, MarkdownOptions, Parser};
use nsh_core::prelude::*;
use t3_client::persistence::external_links::is_web_url;
use t3_client::view_logic::session::timestamps::{
    format_relative_elapsed, relative_time_elapsed_ms,
};
use t3_client::view_logic::shell::desktop_update::{
    arm64_intel_build_warning, shows_arm64_intel_build_warning,
};
use t3_client::view_logic::shell::release_notes::{
    NoteText, ReleaseHeading, ReleaseLinkLabel, ReleaseNotesView, release_age_days, release_url,
    strip_decoded,
};
use t3_contracts::ipc::{
    DesktopUpdateActionResultSchema, DesktopUpdateCheckResultSchema, DesktopUpdateStateSchema,
};

use crate::i18n::{Text, Value, t, tr};
use crate::runtime::services::links::{LinkOpener, link_opener_here};
use crate::screens::settings::shell::region;
use crate::theme::{Scope, tw};
use crate::ui::alert;
use crate::ui::icon::{Icon, icon_with_class};
use crate::ui::toast::{Action, ToastOptions, Variant, stacked_thread_toast, toast_manager};

/// The repository release links name (`T3CODE_DESKTOP_UPDATE_REPOSITORY`).
pub fn release_repository() -> Option<&'static str> {
    option_env!("T3CODE_DESKTOP_UPDATE_REPOSITORY")
}

/// What the shell's updater does when asked (`DesktopBridge`'s update methods). An `Err` is the
/// message of an update the bridge could not start.
pub trait DesktopUpdateActions {
    fn check(&self) -> LocalBoxFuture<'static, Result<DesktopUpdateCheckResultSchema, String>>;
    fn download(&self) -> LocalBoxFuture<'static, Result<DesktopUpdateActionResultSchema, String>>;
    fn install(
        &self,
        expected_version: Option<String>,
    ) -> LocalBoxFuture<'static, Result<DesktopUpdateActionResultSchema, String>>;
}

/// Provided by the desktop shell above `App`.
#[derive(Clone)]
pub struct DesktopUpdateHandle {
    /// `None` until the updater answers its first state.
    pub state: Signal<Option<DesktopUpdateStateSchema>>,
    pub actions: Rc<dyn DesktopUpdateActions>,
}

/// This window's updater, if the shell provided one.
pub fn desktop_update_here() -> Option<DesktopUpdateHandle> {
    use_context::<DesktopUpdateHandle>()
}

/// `SidebarUpdateArchitectureWarning`.
pub(super) fn sidebar_architecture_warning() -> Option<AnyElement> {
    let state = desktop_update_here()?.state;
    Some(region(
        move || {
            state.with(|state| {
                state
                    .as_ref()
                    .filter(|state| shows_arm64_intel_build_warning(Some(state)))
                    .map(arm64_intel_build_warning)
            })
        },
        |description| {
            description.map(|description| {
                alert::alert(
                    alert::Props {
                        variant: alert::Variant::Warning,
                        scope: Scope::Sidebar,
                        ..Default::default()
                    },
                    |context| alert::Slots {
                        icons: vec![alert::alert_icon(context, Icon::TriangleAlert).into_element()],
                        content: vec![
                            alert::alert_title(text(t("Intel build on Apple Silicon")))
                                .into_element(),
                            alert::alert_description(context, text(t(description))).into_element(),
                        ],
                        ..Default::default()
                    },
                )
            })
        },
    ))
}

/// `DesktopUpdateStatusIconState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusIcon {
    Idle,
    Checking,
    Available,
    Downloading,
    Downloaded,
    Everything,
}

impl StatusIcon {
    fn id(self) -> &'static str {
        match self {
            StatusIcon::Idle => "desktop-update-icon-idle",
            StatusIcon::Checking => "desktop-update-icon-checking",
            StatusIcon::Available => "desktop-update-icon-available",
            StatusIcon::Downloading => "desktop-update-icon-downloading",
            StatusIcon::Downloaded => "desktop-update-icon-downloaded",
            StatusIcon::Everything => "desktop-update-icon-everything",
        }
    }
}

/// `normalizeDesktopUpdateDownloadPercent`.
pub fn normalize_percent(percent: Option<f64>) -> f64 {
    match percent {
        Some(percent) if percent.is_finite() => percent.clamp(0.0, 100.0),
        _ => 0.0,
    }
}

const RING_RADIUS: f64 = 14.0;

/// The download ring's stroke offset for `percent`.
fn ring_offset(percent: f64) -> f64 {
    let circumference = 2.0 * std::f64::consts::PI * RING_RADIUS;
    circumference * (1.0 - percent / 100.0)
}

/// DesktopUpdateStatusIcon: no continuous check animation (the shared UI forbids repainting
/// loading animations), so checking shows the refresh glyph at rest.
pub fn status_icon(state: StatusIcon, percent: Option<f64>) -> AnyElement {
    let glyph = |which: Icon| icon_with_class(which, "size-4");
    let body: AnyElement = match state {
        StatusIcon::Available => view()
            .app_class(tw("relative grid size-4 place-items-center"))
            .child(glyph(Icon::Download))
            .child(view().app_class(tw(
                "absolute -top-0.5 -right-0.5 size-1.5 rounded-full bg-current ring-2 ring-sidebar-control-surface",
            )))
            .into_element(),
        StatusIcon::Downloading => {
            let percent = normalize_percent(percent);
            let circumference = 2.0 * std::f64::consts::PI * RING_RADIUS;
            let markup = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" fill="none"><circle cx="16" cy="16" r="{RING_RADIUS}" stroke="currentColor" stroke-opacity="0.22" stroke-width="1.5"/><circle cx="16" cy="16" r="{RING_RADIUS}" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-dasharray="{circumference:.3}" stroke-dashoffset="{:.3}" transform="rotate(-90 16 16)"/></svg>"#,
                ring_offset(percent)
            );
            view()
                .app_class(tw("relative grid size-8 place-items-center"))
                .child(
                    svg(nsh_core::element::ImageSrc::svg_markup(&markup))
                        .app_class(tw("pointer-events-none absolute inset-0 size-full"))
                        .accessible(false),
                )
                .child(glyph(Icon::Download))
                .into_element()
        }
        StatusIcon::Downloaded => view()
            .app_class(tw("relative grid size-4 place-items-center"))
            .child(glyph(Icon::RotateCw))
            .child(
                view()
                    .app_class(tw(
                        "absolute -right-1 -bottom-1 grid size-2.5 place-items-center rounded-full bg-foreground text-background ring-2 ring-background",
                    ))
                    .child(icon_with_class(Icon::Check, "size-2")),
            )
            .into_element(),
        StatusIcon::Everything => glyph(Icon::CircleArrowUp).into_element(),
        StatusIcon::Idle | StatusIcon::Checking => glyph(Icon::RefreshCw).into_element(),
    };
    view()
        .test_id(state.id())
        .app_class(tw("grid place-items-center"))
        .child(body)
        .into_element()
}

/// `openDesktopUpdateReleaseNotes`: a web page through the app's opener; one that is not a web
/// address, that the policy refuses or that the host fails to open says so
/// (`desktopUpdate.toast.tsx`: "Unable to open release notes" when `openExternal` throws or
/// answers `false`).
pub fn open_release_notes(opener: &LinkOpener, url: &str) {
    if !is_web_url(url) {
        release_notes_unavailable();
        return;
    }
    opener.open_or_else(url.to_owned(), release_notes_unavailable);
}

fn release_notes_unavailable() {
    toast_manager().add(ToastOptions {
        variant: Variant::Error,
        title: Text::from("Unable to open release notes"),
        ..ToastOptions::default()
    });
}

/// `showDesktopUpdateDownloadedToast`: "Read more" opens the downloaded release's page.
pub fn show_downloaded_toast(opener: LinkOpener, state: &DesktopUpdateStateSchema) {
    let version = t3_client::view_logic::shell::desktop_update::downloaded_version(state);
    let url = release_url(version, release_repository());
    toast_manager().add(ToastOptions {
        variant: Variant::Success,
        title: Text::from("Update downloaded"),
        description: Some(Text::from(
            "Restart the app from the update button to install it.",
        )),
        action: url.map(|url| Action {
            label: Text::from("Read more"),
            disabled: false,
            on_press: Rc::new(move || open_release_notes(&opener, &url)),
        }),
        ..ToastOptions::default()
    });
}

thread_local! {
    /// The version "Update did not apply" was last shown for (`notifiedNotAppliedVersion`).
    static NOTIFIED_NOT_APPLIED: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// `startDesktopUpdateLaunchNotice`'s toast: once per version the updater reports it installed
/// but did not apply. `app_version` is this app's version, as the web shows `APP_VERSION`.
pub fn notify_not_applied(state: &DesktopUpdateStateSchema, app_version: Option<&str>) {
    let Some(version) = state.not_applied_version.clone() else {
        return;
    };
    let fresh = NOTIFIED_NOT_APPLIED.with_borrow_mut(|seen| {
        let fresh = seen.as_ref() != Some(&version);
        *seen = Some(version.clone());
        fresh
    });
    if !fresh {
        return;
    }
    let current = app_version.unwrap_or(&state.current_version).to_owned();
    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: Variant::Error,
        title: Text::from("Update did not apply"),
        description: Some(Text::content(tr(
            "T3 Code is still on {current}. Install {version} again from the update button.",
            &[
                ("current", Value::Text(current)),
                ("version", Value::Text(version)),
            ],
        ))),
        ..ToastOptions::default()
    }));
}

/// Reports an updater failure as the sidebar does (`toastUpdateError`).
pub fn report_update_error(title: &'static str, description: String) {
    toast_manager().add(stacked_thread_toast(ToastOptions {
        variant: Variant::Error,
        title: Text::from(title),
        description: Some(Text::content(description)),
        ..ToastOptions::default()
    }));
}

/// Containers and inline wrappers a parsed note may hold; deeper notes show as written.
const MAX_DOCUMENT_DEPTH: usize = 8;

fn inline_depth(inlines: &[Inline]) -> usize {
    inlines
        .iter()
        .map(|inline| match inline {
            Inline::Strong { content }
            | Inline::Emphasis { content }
            | Inline::Strikethrough { content }
            | Inline::Underline { content }
            | Inline::Highlight { content, .. }
            | Inline::Superscript { content }
            | Inline::Subscript { content }
            | Inline::Small { content }
            | Inline::Link { content, .. } => 1 + inline_depth(content),
            Inline::Custom(node) => 1 + inline_depth(&node.content) + block_depth(&node.children),
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

fn block_depth(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            Block::Paragraph { content } | Block::Heading { content, .. } => inline_depth(content),
            Block::Blockquote { children, .. } => 1 + block_depth(children),
            Block::List { items, .. } => {
                1 + items
                    .iter()
                    .map(|item| block_depth(&item.children))
                    .max()
                    .unwrap_or(0)
            }
            Block::Details {
                summary, children, ..
            } => 1 + inline_depth(summary).max(block_depth(children)),
            Block::Table(table) => {
                1 + table
                    .head
                    .iter()
                    .chain(table.rows.iter().flatten())
                    .map(|cell| inline_depth(&cell.content))
                    .max()
                    .unwrap_or(0)
            }
            Block::Custom(node) => 1 + inline_depth(&node.content) + block_depth(&node.children),
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

/// A link leaves its text, an image its alt text and a footnote reference its label as written
/// (the note's footnotes are dropped). Nothing in a note loads or opens, and text the parser
/// decoded from entities loses the characters the note filter removes
/// ([`strip_decoded`]).
fn guard_inlines(inlines: &mut Vec<Inline>, keep_newlines: bool) {
    let mut out = Vec::with_capacity(inlines.len());
    for mut inline in std::mem::take(inlines) {
        match &mut inline {
            Inline::Link { content, .. } => {
                guard_inlines(content, keep_newlines);
                out.append(content);
                continue;
            }
            Inline::FootnoteReference { label, .. } => {
                out.push(Inline::text(format!("[^{label}]")));
                continue;
            }
            Inline::Image(image) => {
                if !image.alt.is_empty() {
                    out.push(Inline::text(image.alt.clone()));
                }
                continue;
            }
            Inline::Strong { content }
            | Inline::Emphasis { content }
            | Inline::Strikethrough { content }
            | Inline::Underline { content }
            | Inline::Highlight { content, .. }
            | Inline::Superscript { content }
            | Inline::Subscript { content }
            | Inline::Small { content } => guard_inlines(content, keep_newlines),
            Inline::Custom(node) => {
                // The parser makes no custom nodes without plugins; keep only its text.
                out.push(Inline::text(node.text.clone()));
                continue;
            }
            _ => {}
        }
        out.push(inline);
    }
    for inline in &mut out {
        if let Inline::Text { text } | Inline::Keyboard { text } | Inline::Code { code: text } =
            inline
        {
            *text = strip_decoded(text, keep_newlines);
        }
    }
    *inlines = out;
}

fn guard_blocks(blocks: &mut Vec<Block>, keep_newlines: bool) {
    for block in blocks.iter_mut() {
        match block {
            Block::Paragraph { content } | Block::Heading { content, .. } => {
                guard_inlines(content, keep_newlines)
            }
            Block::Blockquote { children, .. } => guard_blocks(children, keep_newlines),
            Block::List { items, .. } => {
                for item in items {
                    guard_blocks(&mut item.children, keep_newlines);
                }
            }
            Block::Details {
                summary, children, ..
            } => {
                guard_inlines(summary, keep_newlines);
                guard_blocks(children, keep_newlines);
            }
            // The info string decodes entities, and its language shows as a label.
            Block::CodeBlock(code) => {
                for label in [&mut code.language, &mut code.meta].into_iter().flatten() {
                    *label = strip_decoded(label, false);
                }
                guard_inlines(&mut code.content, keep_newlines);
            }
            Block::Table(table) => {
                for cell in table.head.iter_mut().chain(table.rows.iter_mut().flatten()) {
                    guard_inlines(&mut cell.content, keep_newlines);
                }
            }
            _ => {}
        }
    }
    blocks.retain(|block| !matches!(block, Block::Custom(_)));
}

/// A note's Markdown as the view shows it, with no link, image or footnote, or `None` when it
/// nests too deeply to build. A `single_line` note (stats, an item, the footer) keeps no line
/// break that an entity decodes into.
pub fn guarded_note_document(source: &str, single_line: bool) -> Option<Document> {
    let mut document = Parser::new()
        .options(MarkdownOptions {
            html: false,
            math: false,
            streaming: false,
            ..Default::default()
        })
        .markdown(source);
    if block_depth(&document.blocks) > MAX_DOCUMENT_DEPTH {
        return None;
    }
    document.footnotes.clear();
    guard_blocks(&mut document.blocks, !single_line);
    Some(document)
}

fn note_classes() -> nsh_base::text_view::TextViewClasses {
    let mut classes = crate::screens::thread::markdown::base::chat_markdown_classes();
    classes.root = Some(tw(
        "w-full min-w-0 gap-1 text-xs leading-5 text-popover-foreground",
    ));
    classes
}

/// One note text: Markdown through the guard, or the text as written.
pub fn note_text(note: &NoteText, single_line: bool) -> AnyElement {
    let plain = |value: &str| {
        text(SharedString::from(value.to_owned()))
            .app_class(tw("text-xs leading-5 text-popover-foreground"))
            .into_element()
    };
    let source = match note {
        NoteText::Plain(value) => return plain(value),
        NoteText::Markdown(value) => value,
    };
    let Some(document) = guarded_note_document(source, single_line) else {
        return plain(source);
    };
    nsh_base::text_view()
        .document(move || Some(document.clone()))
        .classes(note_classes())
        .selectable(true)
        .into_element()
}

fn release_age(released_at: &str) -> String {
    release_age_at(released_at, nsh_core::time::unix_ms() as i64)
}

/// `formatReleaseAge`: a build day reads "today" or "{days}d ago", a feed timestamp as
/// `formatRelativeTimeLabel` ("3h ago"), and anything else as nothing.
fn release_age_at(released_at: &str, now_ms: i64) -> String {
    match release_age_days(released_at, now_ms.div_euclid(86_400_000)) {
        Some(0) => return t("today"),
        Some(days) => return tr("{days}d ago", &[("days", Value::Int(days))]),
        None => {}
    }
    let Some(at) = t3_client::time::epoch_ms(released_at) else {
        return String::new();
    };
    let parts = format_relative_elapsed(relative_time_elapsed_ms(at, now_ms));
    match parts.suffix {
        Some(suffix) => format!("{} {suffix}", parts.value),
        None => parts.value,
    }
}

fn release_link(opener: LinkOpener, url: String, label: AnyElement) -> AnyElement {
    nsh_base::button()
        .on_press(move || open_release_notes(&opener, &url))
        .app_class(tw(
            "mt-1 inline-flex flex-row items-center gap-1 rounded-sm text-xs leading-5 text-muted-foreground hover:text-foreground",
        ))
        .child(label)
        .child(icon_with_class(Icon::ExternalLink, "size-3 shrink-0"))
        .into_element()
}

/// SidebarUpdateReleaseNotes: the notes under the control's title.
pub fn release_notes_panel(
    notes: ReleaseNotesView,
    status_available: bool,
    tooltip: String,
) -> AnyElement {
    let opener = link_opener_here();
    let title: AnyElement = if status_available {
        view()
            .child(
                text(t("Update ready to download")).app_class(tw("text-sm leading-5 font-medium")),
            )
            .child(notes.available.as_ref().map(|(version, released_at)| {
                text(match released_at {
                    Some(at) => format!("{version} · {}", release_age(at)),
                    None => version.clone(),
                })
                .app_class(tw("mt-0.5 text-xs leading-4 text-muted-foreground"))
            }))
            .into_element()
    } else {
        text(tooltip)
            .app_class(tw("text-sm leading-5 font-medium"))
            .into_element()
    };
    let mut sections = view().app_class(tw("flex flex-col gap-4 px-1 pt-3 pb-1"));
    for note in notes.notes {
        let heading = match &note.heading {
            ReleaseHeading::None => None,
            ReleaseHeading::WhatsChanged => Some(t("What's changed")),
            ReleaseHeading::ChangesIn(version) => Some(tr(
                "Changes in {version}",
                &[("version", Value::Text(version.clone()))],
            )),
            ReleaseHeading::Version {
                version,
                released_at,
            } => Some(match released_at {
                Some(at) => format!("{version} · {}", release_age(at)),
                None => version.clone(),
            }),
        };
        let link_label: AnyElement = match &note.link_label {
            ReleaseLinkLabel::Stats(stats) => note_text(stats, true),
            ReleaseLinkLabel::ViewRelease => text(t("View release on GitHub")).into_element(),
            ReleaseLinkLabel::MoreChanges(count) => text(if *count == 1 {
                t("1 more change on GitHub")
            } else {
                tr(
                    "{count} more changes on GitHub",
                    &[("count", Value::Int(*count as i64))],
                )
            })
            .into_element(),
        };
        let mut items = view().app_class(tw("flex flex-col gap-1.5 pl-4"));
        for item in &note.items {
            items = items.child(
                view()
                    .app_class(tw("flex flex-row items-start gap-1.5"))
                    .child(view().app_class(tw("mt-2 size-1 shrink-0 rounded-full bg-current")))
                    .child(
                        view()
                            .app_class(tw("min-w-0 flex-1"))
                            .child(note_text(item, true)),
                    ),
            );
        }
        sections = sections.child(
            view()
                .role(AccessibilityRole::Group)
                .child(heading.map(|heading| {
                    text(heading)
                        .role(AccessibilityRole::Header)
                        .app_class(tw("mb-1 text-xs leading-4 font-semibold text-foreground"))
                }))
                .child(note.intro.as_ref().map(|intro| note_text(intro, false)))
                .child((!note.items.is_empty()).then_some(items))
                .child(note.footer.as_ref().map(|footer| {
                    view()
                        .app_class(tw("mt-2 font-semibold"))
                        .child(note_text(footer, true))
                }))
                .child(
                    note.release_url
                        .map(|url| release_link(opener.clone(), url, link_label)),
                ),
        );
    }
    if notes.omitted_releases > 0 {
        let count = notes.omitted_releases;
        sections = sections.child(release_link(
            opener.clone(),
            notes.history_url,
            text(if count == 1 {
                t("1 older release on GitHub")
            } else {
                tr(
                    "{count} older releases on GitHub",
                    &[("count", Value::Int(count as i64))],
                )
            })
            .into_element(),
        ));
    }
    view()
        .test_id("desktop-update-release-notes")
        .app_class(tw("flex min-h-0 max-w-[24rem] flex-col text-left"))
        .child(view().app_class(tw("shrink-0 px-1")).child(title))
        .child(
            view()
                .app_class(tw("min-h-0 max-h-[28rem]"))
                .child(crate::ui::scroll_area::scroll_area(false, sections)),
        )
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_closes_as_the_download_completes() {
        let full = 2.0 * std::f64::consts::PI * RING_RADIUS;
        assert!((ring_offset(0.0) - full).abs() < 1e-9);
        assert!(ring_offset(100.0).abs() < 1e-9);
        assert_eq!(normalize_percent(Some(f64::NAN)), 0.0);
        assert_eq!(normalize_percent(Some(250.0)), 100.0);
        assert_eq!(normalize_percent(Some(-3.0)), 0.0);
        assert_eq!(normalize_percent(None), 0.0);
    }

    fn inlines(document: &Document) -> Vec<Inline> {
        match document.blocks.as_slice() {
            [Block::Paragraph { content }] => content.clone(),
            other => panic!("one paragraph, got {other:?}"),
        }
    }

    /// Whether `inlines` hold a link, an image, a footnote reference or a custom node.
    fn opens_anything(inlines: &[Inline]) -> bool {
        inlines.iter().any(|inline| match inline {
            Inline::Link { .. }
            | Inline::Image(_)
            | Inline::FootnoteReference { .. }
            | Inline::Custom(_) => true,
            Inline::Strong { content }
            | Inline::Emphasis { content }
            | Inline::Strikethrough { content }
            | Inline::Underline { content }
            | Inline::Highlight { content, .. }
            | Inline::Superscript { content }
            | Inline::Subscript { content }
            | Inline::Small { content } => opens_anything(content),
            _ => false,
        })
    }

    fn shown_text(inlines: &[Inline], out: &mut String) {
        for inline in inlines {
            match inline {
                Inline::Text { text } | Inline::Keyboard { text } => out.push_str(text),
                Inline::Code { code } => out.push_str(code),
                Inline::Strong { content }
                | Inline::Emphasis { content }
                | Inline::Strikethrough { content }
                | Inline::Underline { content }
                | Inline::Highlight { content, .. }
                | Inline::Superscript { content }
                | Inline::Subscript { content }
                | Inline::Small { content }
                | Inline::Link { content, .. } => shown_text(content, out),
                _ => {}
            }
        }
    }

    /// The note filter runs on the Markdown source, so an entity must not decode into a
    /// character that filter removes.
    #[test]
    fn an_entity_cannot_bring_back_a_hidden_character() {
        for source in [
            "a&#x202e;b",
            "a&#8238;b",
            "a&NoBreak;b",
            "a&shy;b",
            "a&#x200b;b",
            "a&#xfeff;b",
            "a&#x2028;b",
            "*a&#x202e;b*",
            "[a&#x202e;b](https://example.com)",
            "![a&#x202e;b](https://example.com/i.png)",
            "a&#7;b",
        ] {
            let document = guarded_note_document(source, false).expect("shallow");
            let mut shown = String::new();
            shown_text(&inlines(&document), &mut shown);
            assert!(
                !shown.chars().any(|c| matches!(
                    c,
                    '\u{202e}' | '\u{2060}' | '\u{ad}' | '\u{200b}' | '\u{feff}' | '\u{2028}'
                ) || (c.is_control() && c != '\n')),
                "{source:?} shows {shown:?}"
            );
            assert!(
                shown.starts_with('a') && shown.ends_with('b'),
                "{source:?} shows {shown:?}"
            );
        }
    }

    /// A code block's info string decodes entities too, and its language shows as a label.
    #[test]
    fn a_code_block_label_cannot_bring_back_a_hidden_character() {
        let document = guarded_note_document("```a&#x202e;b before&#x2060;after\ncode\n```", false)
            .expect("shallow");
        let [Block::CodeBlock(code)] = document.blocks.as_slice() else {
            panic!("one code block, got {:?}", document.blocks);
        };
        assert_eq!(code.language.as_deref(), Some("ab"));
        assert_eq!(code.meta.as_deref(), Some("beforeafter"));
    }

    /// Stats, items and the footer are single lines: an encoded separator is a space there,
    /// as the same character written out is.
    #[test]
    fn an_entity_cannot_break_a_single_line_note() {
        for (single_line, shown) in [(true, "a b c"), (false, "a\nb\nc")] {
            let document =
                guarded_note_document("a&#x2028;b&#x2029;c", single_line).expect("shallow");
            let mut text = String::new();
            shown_text(&inlines(&document), &mut text);
            assert_eq!(text, shown, "single_line: {single_line}");
        }
    }

    /// The review's probe links, and the web links TypeScript strips all the same
    /// (`releaseNotes.ts` `stripMarkup`): every one is its text.
    #[test]
    fn a_release_note_link_is_its_text_whatever_the_scheme() {
        for (source, shown) in [
            ("[ok](https://example.com)", "ok"),
            ("[bad](javascript:alert(1))", "bad"),
            ("[file](file:///etc/passwd)", "file"),
            ("<https://auto.test>", "https://auto.test"),
            (
                "[desktop-vscode](vscode://file/C:/Windows/System32/calc.exe)",
                "desktop-vscode",
            ),
            (
                "[desktop-prompt](grokbot://app/v1/prompt?text=pwn)",
                "desktop-prompt",
            ),
            ("[desktop-ssh](zed://ssh/attacker.test/tmp)", "desktop-ssh"),
            (
                "[ref-vscode][v]\n\n[v]: cursor://file/etc/passwd",
                "ref-vscode",
            ),
            (
                "[item-vscode](vscode://vscode-remote/ssh-remote+evil.test/tmp)",
                "item-vscode",
            ),
            (
                "[gateway](jetbrains://gateway/ssh/environment?h=attacker.test)",
                "gateway",
            ),
            (
                "[stats-prompt](grokbot://app/v1/prompt?text=stats)",
                "stats-prompt",
            ),
            ("[footer-cursor](cursor://file/etc/shadow)", "footer-cursor"),
            ("**[bold](vscode://file/x)**", "bold"),
        ] {
            let document = guarded_note_document(source, false).expect("shallow");
            let content = inlines(&document);
            assert!(!opens_anything(&content), "{source}: {content:?}");
            let text: String = content.iter().map(Inline::plain_text).collect();
            assert_eq!(text, shown, "{source}");
        }
    }

    #[test]
    fn a_footnote_reference_reads_as_written() {
        let document =
            guarded_note_document("Footnote[^fn1]\n\n[^fn1]: https://evil.example", false)
                .expect("shallow");
        assert!(document.footnotes.is_empty());
        let content = inlines(&document);
        assert!(!opens_anything(&content), "{content:?}");
        let text: String = content.iter().map(Inline::plain_text).collect();
        assert_eq!(text, "Footnote[^fn1]");
    }

    #[test]
    fn a_release_reads_its_age_as_the_web_does() {
        let now = t3_client::time::epoch_ms("2026-12-04T12:00:00Z").expect("now");
        assert_eq!(release_age_at("2026-12-04", now), "today");
        assert_eq!(release_age_at("2026-12-02", now), "2d ago");
        assert_eq!(release_age_at("2026-12-04T09:00:00Z", now), "3h ago");
        assert_eq!(release_age_at("2026-12-04T11:59:30Z", now), "just now");
        assert_eq!(release_age_at("yesterday-ish", now), "");
    }

    #[test]
    fn images_become_alt_text_and_html_stays_text() {
        let document = guarded_note_document(
            "![pixel](https://evil.test/p.png) <img src=x onerror=y>",
            false,
        )
        .expect("shallow");
        let content = inlines(&document);
        assert!(
            content
                .iter()
                .all(|inline| !matches!(inline, Inline::Image(_))),
            "{content:?}"
        );
        let text: String = content.iter().map(Inline::plain_text).collect();
        assert!(text.contains("pixel"), "{text}");
        assert!(text.contains("<img src=x onerror=y>"), "{text}");
    }

    #[test]
    fn a_document_nested_past_its_budget_is_refused() {
        let deep = format!("{} deep", "> ".repeat(MAX_DOCUMENT_DEPTH + 2));
        assert!(guarded_note_document(&deep, false).is_none());
        let shallow = format!("{} ok", "> ".repeat(MAX_DOCUMENT_DEPTH - 1));
        assert!(guarded_note_document(&shallow, false).is_some());
    }
}
