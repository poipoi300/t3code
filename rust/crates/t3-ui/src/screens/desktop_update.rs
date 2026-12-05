//! The desktop app's own update: DesktopUpdateStatusIcon.tsx, desktopUpdate.toast.tsx and
//! SidebarUpdateReleaseNotes.tsx.
//!
//! The desktop shell owns the updater and provides a [`DesktopUpdateHandle`] above `App` (the
//! web's `window.desktopBridge` update methods). Without one (web, phone, a build without an
//! updater) nothing here shows, as the web shows nothing outside Electron.
//!
//! Release notes come from a remote release feed. The client bounds them
//! (`t3_client::view_logic::shell::release_notes`); this view parses each text with raw HTML off,
//! shows images as their alt text, and keeps only links the app's opener policy accepts
//! (`safe_external_url`). Unlike a chat message, a note resolves no local file or thread link.

use std::rc::Rc;

use futures::future::LocalBoxFuture;
use nsh_base::text_view::{Block, CustomNode, Document, Inline, MarkdownOptions, Parser};
use nsh_core::prelude::*;
use t3_client::view_logic::shell::release_notes::{
    NoteText, ReleaseHeading, ReleaseLinkLabel, ReleaseNotesView, release_age_days, release_url,
};
use t3_contracts::ipc::{
    DesktopUpdateActionResultSchema, DesktopUpdateCheckResultSchema, DesktopUpdateStateSchema,
};

use crate::i18n::{Text, Value, t, tr};
use crate::runtime::services::links::{LinkOpener, external_link, link_opener_here};
use crate::theme::tw;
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

/// `openDesktopUpdateReleaseNotes`: through the app's opener; a refused or failed open says so.
pub fn open_release_notes(opener: &LinkOpener, url: &str) {
    if opener.checked(url).is_some() {
        opener.open(url.to_owned());
    } else {
        toast_manager().add(ToastOptions {
            variant: Variant::Error,
            title: Text::from("Unable to open release notes"),
            ..ToastOptions::default()
        });
    }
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

const NOTE_LINK: &str = "release-note-link";

/// Links the opener accepts become [`NOTE_LINK`] nodes; any other link leaves its text, and an
/// image leaves its alt text. Nothing in a note loads or opens without the policy.
fn guard_inlines(inlines: &mut Vec<Inline>, accept: &dyn Fn(&str) -> bool) {
    let mut out = Vec::with_capacity(inlines.len());
    for mut inline in std::mem::take(inlines) {
        match &mut inline {
            Inline::Link { url, content, .. } => {
                guard_inlines(content, accept);
                match accept(url) {
                    true => out.push(Inline::Custom(
                        CustomNode::new(NOTE_LINK)
                            .with_attribute("href", url.clone())
                            .with_text(content.iter().map(Inline::plain_text).collect::<String>())
                            .with_content(std::mem::take(content)),
                    )),
                    false => out.append(content),
                }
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
            | Inline::Small { content } => guard_inlines(content, accept),
            Inline::Custom(node) => {
                // The parser makes no custom nodes without plugins; keep only its text.
                out.push(Inline::text(node.text.clone()));
                continue;
            }
            _ => {}
        }
        out.push(inline);
    }
    *inlines = out;
}

fn guard_blocks(blocks: &mut Vec<Block>, accept: &dyn Fn(&str) -> bool) {
    for block in blocks.iter_mut() {
        match block {
            Block::Paragraph { content } | Block::Heading { content, .. } => {
                guard_inlines(content, accept)
            }
            Block::Blockquote { children, .. } => guard_blocks(children, accept),
            Block::List { items, .. } => {
                for item in items {
                    guard_blocks(&mut item.children, accept);
                }
            }
            Block::Details {
                summary, children, ..
            } => {
                guard_inlines(summary, accept);
                guard_blocks(children, accept);
            }
            Block::Table(table) => {
                for cell in table.head.iter_mut().chain(table.rows.iter_mut().flatten()) {
                    guard_inlines(&mut cell.content, accept);
                }
            }
            _ => {}
        }
    }
    blocks.retain(|block| !matches!(block, Block::Custom(_)));
}

/// A note's Markdown as the view shows it, or `None` when it nests too deeply to build. `accept`
/// is the opener policy: a link it refuses keeps only its text.
pub fn guarded_note_document(source: &str, accept: &dyn Fn(&str) -> bool) -> Option<Document> {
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
    guard_blocks(&mut document.blocks, accept);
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
pub fn note_text(note: &NoteText) -> AnyElement {
    let opener = link_opener_here();
    let plain = |value: &str| {
        text(SharedString::from(value.to_owned()))
            .app_class(tw("text-xs leading-5 text-popover-foreground"))
            .into_element()
    };
    let source = match note {
        NoteText::Plain(value) => return plain(value),
        NoteText::Markdown(value) => value,
    };
    let Some(document) = guarded_note_document(source, &|url| opener.checked(url).is_some()) else {
        return plain(source);
    };
    nsh_base::text_view()
        .document(move || Some(document.clone()))
        .classes(note_classes())
        .render_custom(move |node: &CustomNode| {
            let Some(href) = node.attributes.get("href").cloned() else {
                return text(SharedString::from(node.text.clone())).into_element();
            };
            let label = node.text.clone();
            let content = Document::new(vec![Block::paragraph(node.content.clone())]);
            untracked(move || {
                external_link(move || Some(href.clone()), |_| {})
                    .accessibility_label(Some(SharedString::from(label.clone())))
                    .app_class(tw("text-info-foreground no-underline"))
                    .child(
                        nsh_base::text_view()
                            .document(Some(content))
                            .classes(note_classes()),
                    )
                    .into_element()
            })
        })
        .selectable(true)
        .into_element()
}

/// `formatReleaseAge` for a build day; feed timestamps show as written.
fn release_age(released_at: &str) -> String {
    let today = (nsh_core::time::unix_ms() / 86_400_000.0).floor() as i64;
    match release_age_days(released_at, today) {
        Some(0) => t("today"),
        Some(days) => tr("{days}d ago", &[("days", Value::Int(days))]),
        None => released_at.to_owned(),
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
            ReleaseLinkLabel::Stats(stats) => note_text(stats),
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
                            .child(note_text(item)),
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
                .child(note.intro.as_ref().map(note_text))
                .child((!note.items.is_empty()).then_some(items))
                .child(note.footer.as_ref().map(|footer| {
                    view()
                        .app_class(tw("mt-2 font-semibold"))
                        .child(note_text(footer))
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

    fn web(url: &str) -> bool {
        t3_client::persistence::external_links::safe_external_url(
            url,
            t3_client::persistence::external_links::ExternalUrlSurface::Web,
        )
        .is_some()
    }

    fn inlines(document: &Document) -> Vec<Inline> {
        match document.blocks.as_slice() {
            [Block::Paragraph { content }] => content.clone(),
            other => panic!("one paragraph, got {other:?}"),
        }
    }

    #[test]
    fn only_links_the_policy_accepts_stay_links() {
        let document = guarded_note_document(
            "[ok](https://example.com) [bad](javascript:alert(1)) [file](file:///etc/passwd) <https://auto.test>",
            &web,
        )
        .expect("shallow");
        let links: Vec<_> = inlines(&document)
            .into_iter()
            .filter_map(|inline| match inline {
                Inline::Custom(node) if node.name == NOTE_LINK => {
                    node.attributes.get("href").cloned()
                }
                Inline::Link { url, .. } => panic!("unguarded link {url}"),
                _ => None,
            })
            .collect();
        assert_eq!(links, ["https://example.com", "https://auto.test"]);
        let text: String = inlines(&document).iter().map(Inline::plain_text).collect();
        assert!(text.contains("bad") && text.contains("file"), "{text}");
    }

    #[test]
    fn images_become_alt_text_and_html_stays_text() {
        let document = guarded_note_document(
            "![pixel](https://evil.test/p.png) <img src=x onerror=y>",
            &web,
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
        assert!(guarded_note_document(&deep, &web).is_none());
        let shallow = format!("{} ok", "> ".repeat(MAX_DOCUMENT_DEPTH - 1));
        assert!(guarded_note_document(&shallow, &web).is_some());
    }
}
