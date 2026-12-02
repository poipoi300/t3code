//! A selection belongs to one mounted assistant cell. Its citation uses the rendered
//! message's coordinates, which survive virtualization and can be shared with the web.
use std::{ops::Range, rc::Rc, time::Duration};

use nsh_base::text_view::TextViewSource;
use nsh_core::prelude::*;
use t3_client::{
    thread_views::{
        composer::reply::{create_assistant_text_selector, resolve_assistant_text},
        document::utf16_len,
    },
    types::ThreadKey,
};
use t3_contracts::{
    assistant_citations::{ASSISTANT_CITATION_MAX_TEXT_LENGTH, AssistantCitation},
    base_schemas::MessageId,
};

use super::blocks::flatten::BlockId;
use crate::{
    i18n::{Text, t},
    screens::composer::chips::CitationAction,
    state::nav::{Navigator, Route},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        toast::{ToastOptions, Variant, toast_manager},
    },
};

pub(super) type InsertCitation = Rc<dyn Fn(&AssistantCitation) -> bool>;

#[derive(Clone)]
pub(super) struct ThreadCitations {
    key: ThreadKey,
    pub request: Signal<Option<Rc<AssistantCitation>>>,
    pub insert: Stored<Option<InsertCitation>>,
    pub mark: Signal<Option<Rc<CitationMark>>>,
    warned: Stored<Option<Rc<AssistantCitation>>>,
}

// Cross-thread activation is consumed by the foreground destination workspace.
#[derive(Clone, Default)]
struct PendingCitation(Option<Rc<AssistantCitation>>);

pub(super) fn source_thread(citation: &AssistantCitation) -> ThreadKey {
    ThreadKey {
        environment: citation.environment_id.clone(),
        thread: citation.thread_id.clone(),
    }
}

impl ThreadCitations {
    pub fn new(key: ThreadKey) -> Self {
        let pending = global::<PendingCitation>();
        let request = signal_with(None, SignalEquals::Never);
        if let Some(nav) = use_context::<Navigator>() {
            let local = key.clone();
            effect(move || {
                let Some(citation) = pending.get().0 else {
                    return;
                };
                let target = source_thread(&citation);
                if nav.top() != Route::Thread(target.clone()) {
                    pending.set(PendingCitation::default());
                } else if target == local {
                    pending.set(PendingCitation::default());
                    request.set(Some(citation));
                }
            });
        }
        Self {
            key,
            request,
            insert: stored(None),
            mark: signal(None),
            warned: stored(None),
        }
    }

    pub fn feedback(&self) -> CitationFeedback {
        CitationFeedback {
            request: self.request,
            warned: self.warned,
        }
    }

    pub fn for_thread(key: &ThreadKey) -> Option<Self> {
        use_context::<Self>().filter(|state| &state.key == key)
    }

    pub fn open_action(&self) -> CitationAction {
        let pending = global::<PendingCitation>();
        let nav = use_context::<Navigator>();
        let runtime = use_context::<crate::runtime::Rt>();
        let this = self.clone();
        Rc::new(move |citation| {
            let target = source_thread(citation);
            if target == this.key {
                this.request.set(Some(Rc::new(citation.clone())));
            } else if let Some(nav) = nav
                && (target.environment == this.key.environment
                    || runtime.is_some_and(|runtime| {
                        runtime
                            .environments()
                            .iter()
                            .any(|environment| environment.id == target.environment)
                    }))
            {
                nav.open(Route::Thread(target));
                pending.set(PendingCitation(Some(Rc::new(citation.clone()))));
            } else {
                unavailable();
            }
        })
    }
}

pub(super) fn provide_thread_citations(key: ThreadKey) {
    provide_context(ThreadCitations::new(key));
}

pub(super) fn notice(title: &'static str, description: &'static str) {
    toast_manager().add(ToastOptions {
        variant: Variant::Warning,
        title: Text::from(title),
        description: Some(Text::from(description)),
        timeout: Some(Duration::from_secs(6)),
        ..Default::default()
    });
}

pub(super) fn unavailable() {
    notice(
        "The cited response is unavailable",
        "It may have been removed. The selected text is still saved in your citation.",
    );
}

#[derive(Clone, Copy)]
pub(super) struct CitationFeedback {
    request: Signal<Option<Rc<AssistantCitation>>>,
    warned: Stored<Option<Rc<AssistantCitation>>>,
}

impl CitationFeedback {
    pub fn changed(self, request: &Rc<AssistantCitation>) {
        if !self.request.with_untracked(|active| {
            active
                .as_ref()
                .is_some_and(|active| Rc::ptr_eq(active, request))
        }) || self.warned.with(|warned| {
            warned
                .as_ref()
                .is_some_and(|warned| Rc::ptr_eq(warned, request))
        }) {
            return;
        }
        self.warned.replace(Some(request.clone()));
        notice(
            "The quoted text has changed",
            "Showing the source response. The saved quote is unchanged.",
        );
    }
}

#[derive(Debug, Clone)]
pub(super) struct CitationMark {
    pub block: BlockId,
    pub request: Rc<AssistantCitation>,
    // Validate again against the cell's current text before rendering a retained mark.
    pub rendered: String,
    pub range: Range<usize>,
}

impl PartialEq for CitationMark {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.request, &other.request)
            && self.block == other.block
            && self.rendered == other.rendered
            && self.range == other.range
    }
}

pub(super) struct CitationTarget {
    pub block: BlockId,
    pub mark: Option<CitationMark>,
}

struct CitationBlock {
    id: BlockId,
    range: Range<usize>,
    mounts_citation: bool,
}

#[derive(Default)]
pub(super) struct CitationDocument {
    text: String,
    blocks: Vec<CitationBlock>,
}

impl CitationDocument {
    pub fn add(&mut self, block: BlockId, rendered: &str, mounts_citation: bool) {
        if rendered.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let start = self.text.len();
        self.text.push_str(rendered);
        self.blocks.push(CitationBlock {
            id: block,
            range: start..self.text.len(),
            mounts_citation,
        });
    }

    pub fn capture(
        &self,
        key: &ThreadKey,
        message_id: MessageId,
        block: &BlockId,
        source: &TextViewSource,
        selection: &TextSelectionEvent,
    ) -> Option<AssistantCitation> {
        let range = &self.blocks.iter().find(|cell| &cell.id == block)?.range;
        let rendered = &self.text[range.clone()];
        if source.plain_text() != rendered {
            return None;
        }
        let slice = source.selection_range(selection)?;
        let offset = utf16_len(&self.text[..range.start]);
        let from = offset + utf16_len(&rendered[..slice.start]);
        let to = from + utf16_len(&rendered[slice]);
        let selector = create_assistant_text_selector(&self.text, from, to)?;
        Some(AssistantCitation {
            version: 1,
            environment_id: key.environment.clone(),
            thread_id: key.thread.clone(),
            message_id,
            text: selector.text,
            comment: None,
            start: selector.start as u64,
            end: selector.end as u64,
            prefix: selector.prefix,
            suffix: selector.suffix,
        })
    }

    pub fn resolve(&self, citation: &Rc<AssistantCitation>) -> Option<CitationTarget> {
        let range = resolve_assistant_text(&self.text, citation)?;
        let cell = self
            .blocks
            .iter()
            .find(|cell| cell.range.start <= range.start && range.end <= cell.range.end)?;
        let mark = cell.mounts_citation.then(|| CitationMark {
            block: cell.id.clone(),
            request: citation.clone(),
            rendered: self.text[cell.range.clone()].into(),
            range: range.start - cell.range.start..range.end - cell.range.start,
        });
        Some(CitationTarget {
            block: cell.id.clone(),
            mark,
        })
    }
}

pub(super) fn selection_toolbar(
    child: AnyElement,
    citations: ThreadCitations,
    capture: impl Fn(&TextSelectionEvent) -> Option<AssistantCitation> + 'static,
) -> AnyElement {
    let capture = Rc::new(capture);
    let selected = signal(None::<(TextSelectionEvent, AssistantCitation)>);
    let cell = element_ref();
    let cite_button = element_ref();
    let click_capture = capture.clone();
    let focused = signal(false);
    let nav = use_context::<Navigator>();
    let key = citations.key.clone();
    let palette = crate::screens::palette::palette_controller();
    effect(move || {
        let foreground = nav.is_none_or(|nav| nav.top() == Route::Thread(key.clone()));
        if foreground
            && !palette.is_open()
            && !focused.get()
            && selected.with(|selected| {
                selected.as_ref().is_some_and(|(event, _)| {
                    utf16_len(&event.text) <= ASSISTANT_CITATION_MAX_TEXT_LENGTH
                })
            })
        {
            on_key_with(
                "tab",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    for_focus: true,
                    ..Default::default()
                },
                move |_| {
                    focused.set(true);
                    cite_button.focus();
                },
            );
        }
    });
    cite_button.on_focus_in(move || focused.set(true));
    cite_button.on_focus_out(move || focused.set(false));
    view()
        .element_ref(&cell)
        .test_id("assistant-citation-source")
        .selectable(true)
        .on_text_selection_change(move |event: &TextSelectionEvent| {
            if event.text.is_empty() && focused.get_untracked() {
                return;
            }
            selected.set(capture(event).map(|citation| (event.clone(), citation)));
        })
        .child(child)
        .child(dynamic(move || {
            let (selection, citation) = selected.get()?;
            let bounds = selection.page_bounds;
            let too_long = utf16_len(&selection.text) > ASSISTANT_CITATION_MAX_TEXT_LENGTH;
            let capture = click_capture.clone();
            let insert = citations.insert;
            Some(untracked(|| {
                let popup = overlay();
                let popup = match bounds {
                    Some(bounds) => popup.anchor_bounds(move || bounds),
                    None => popup.anchor_content(&cell),
                };
                popup.placement(Placement::Top)
                    .align(Align::End)
                    .offset(px(8.0))
                    .margin(px(8.0))
                    .on_cancel(move || selected.set(None))
                    .on_press_outside(move |_: &Point<Points>| selected.set(None))
                    .child(nsh_base::button()
                        .element_ref(&cite_button)
                        .test_id("assistant-selection-cite")
                        .app_class(tw("z-40 flex items-center gap-1.5 rounded-md border bg-popover px-2 py-1 text-xs text-popover-foreground shadow-md"))
                        .accessibility_label(t(if too_long {
                            "Selection is too long to cite"
                        } else {
                            "Cite selection in composer"
                        }))
                        .disabled(too_long)
                        .on_press(move || {
                            if capture(&selection).as_ref() != Some(&citation) {
                                selected.set(None);
                                return;
                            }
                            let insert = insert.get();
                            if insert.is_some_and(|insert| insert(&citation)) {
                                selected.set(None);
                            } else {
                                notice("The composer is not ready", "Try citing the selection after the connection or pending input is resolved.");
                            }
                        })
                        .child(icon_with_class(Icon::Quote, "size-3.5"))
                        .child(text(t(if too_long { "Shorten selection" } else { "Cite" }))))
            }))
        }))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use t3_client::types::{EnvironmentId, ThreadId};

    #[component]
    fn CitationPendingFixture() -> impl IntoElement {
        let origin = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("origin".into()),
        };
        let target = ThreadKey {
            thread: ThreadId("target".into()),
            ..origin.clone()
        };
        let nav = Navigator::new(Route::Thread(origin.clone()));
        provide_context(nav);
        let origin = ThreadCitations::new(origin);
        let jump = origin.open_action();
        let request = AssistantCitation {
            version: 1,
            environment_id: target.environment.clone(),
            thread_id: target.thread.clone(),
            message_id: MessageId("message".into()),
            text: "quoted text".into(),
            start: 0,
            end: 11,
            prefix: String::new(),
            suffix: String::new(),
            comment: None,
        };
        let return_target = target.clone();
        let mounted = signal(false);
        view()
            .child(
                nsh_base::button()
                    .test_id("queue-jump")
                    .on_press(move || jump(&request))
                    .child(text("Queue jump")),
            )
            .child(
                nsh_base::button()
                    .test_id("leave-target")
                    .on_press(move || nav.open(Route::Home))
                    .child(text("Leave target")),
            )
            .child(
                nsh_base::button()
                    .test_id("return-target")
                    .on_press(move || {
                        nav.open(Route::Thread(return_target.clone()));
                        mounted.set(true);
                    })
                    .child(text("Return target")),
            )
            .child(dynamic(move || {
                mounted.get().then(|| {
                    let destination = ThreadCitations::new(target.clone());
                    text(move || {
                        if destination.request.get().is_some() {
                            "Stale request"
                        } else {
                            "No request"
                        }
                    })
                })
            }))
    }

    #[test]
    fn citation_pending_jump_expires_after_leaving_an_unmounted_destination() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::of::<CitationPendingFixture>())
        })
        .unwrap();
        app.wait_for("id:queue-jump").unwrap();
        app.press("id:queue-jump").unwrap();
        app.press("id:leave-target").unwrap();
        app.press("id:return-target").unwrap();
        app.next_frame(nsh_testing::WAIT).unwrap();
        assert!(app.screen().shows("No request"));
    }
}
