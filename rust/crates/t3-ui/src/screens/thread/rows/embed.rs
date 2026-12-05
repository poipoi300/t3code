//! Port of apps/web/src/components/chat/HtmlRenderFrame.tsx HtmlRenderFrame and McpAppFrame.tsx McpAppFrame.

use nsh_core::prelude::*;
use t3_client::thread_views::embedded_content::{HtmlRenderReference, McpAppReference};
use t3_client::thread_views::messages_timeline::{MessagesTimelineRow, MessagesTimelineRowContent};
use t3_client::types::{ThreadId, ThreadKey};
use t3_contracts::assets::AssetResource;
use t3_contracts::base_schemas::TurnItemId;

use crate::runtime::Shared;

mod guest;

pub(crate) use guest::{FullscreenPin, PageLinks, html_document, reader_awaited};

pub type TimelineRow = Memo<Option<Shared<MessagesTimelineRow>>>;

#[derive(Clone, Copy)]
pub(crate) struct GuestAvailability(
    pub Signal<nsh_core::guest::GuestCapabilities>,
    /// The platform has answered. Until it has, `available` only means "not yet", and a guest
    /// mounted then would claim the page's credentials as if no other could share them.
    pub Signal<bool>,
);

/// What the platform's guests can do, asked once for the page below this call; every guest under
/// it waits for the answer (`guest_ready`).
pub(crate) fn provide_guest_availability() {
    let capabilities = signal(nsh_core::guest::GuestCapabilities::default());
    let resolved = signal(false);
    provide_context(GuestAvailability(capabilities, resolved));
    crate::runtime::tasks::watch(async move {
        capabilities.set(sandboxed_guest_capabilities().await);
        resolved.set(true);
    });
}

/// Whether a guest may be mounted under this context: only once the platform has said how guests
/// of one page share their credential store (the web gives every guest of a page one). A page that
/// never called `provide_guest_availability` mounts none: a guest mounted without the answer is
/// taken for the page's only one, and every later guest is refused.
pub(crate) fn guest_ready() -> bool {
    use_context::<GuestAvailability>().is_some_and(|availability| availability.1.get())
}

pub(crate) fn html_render_dialog_host() -> Option<AnyElement> {
    let client = crate::runtime::rt().backend().client()?;
    Some(guest::html_dialog_host(client))
}

#[derive(Clone, Debug, PartialEq)]
pub struct HtmlRenderRow {
    pub id: String,
    pub thread: ThreadKey,
    pub reference: HtmlRenderReference,
    pub resource: AssetResource,
}

impl HtmlRenderRow {
    pub fn from_row(row: &MessagesTimelineRow, thread: &ThreadKey) -> Option<Self> {
        let MessagesTimelineRowContent::HtmlRender { html_render } = &row.content else {
            return None;
        };
        let reference = HtmlRenderReference::from_projection(html_render)?;
        let resource = reference.asset_resource();
        Some(Self {
            id: row.id.clone(),
            thread: thread.clone(),
            reference,
            resource,
        })
    }
}

/// Port of McpAppFrame.tsx props: inherited apps execute against their source item.
#[derive(Clone, Debug, PartialEq)]
pub struct McpAppRow {
    pub id: String,
    pub source: ThreadKey,
    pub conversation: ThreadKey,
    pub item_id: TurnItemId,
    pub revision: String,
    pub app: McpAppReference,
    pub resource: AssetResource,
}

impl McpAppRow {
    pub fn from_row(row: &MessagesTimelineRow, conversation: &ThreadKey) -> Option<Self> {
        let MessagesTimelineRowContent::McpApp {
            source_thread_id,
            item_id,
            revision,
            mcp_app,
        } = &row.content
        else {
            return None;
        };
        let app = McpAppReference::from_projection(mcp_app)?;
        let resource = app.asset_resource();
        Some(Self {
            id: row.id.clone(),
            source: ThreadKey {
                environment: conversation.environment.clone(),
                thread: ThreadId(source_thread_id.clone()),
            },
            conversation: conversation.clone(),
            item_id: TurnItemId(item_id.clone()),
            revision: revision.clone(),
            app,
            resource,
        })
    }
}

pub fn html_render_frame(row: TimelineRow, thread: ThreadKey) -> impl IntoElement {
    let request = computed(move || {
        row.with(|row| {
            row.as_ref()
                .and_then(|row| HtmlRenderRow::from_row(row, &thread))
        })
    });
    dynamic(move || {
        let request = request.get()?;
        untracked(|| {
            let client = crate::runtime::rt().backend().client()?;
            Some(guest::html_render(request, client))
        })
    })
}

/// `awaiting`: the conversation waits for the reader (TS `awaitingUser`), and full-screen apps
/// step aside.
pub fn mcp_app_frame(
    row: TimelineRow,
    conversation: ThreadKey,
    awaiting: Memo<bool>,
) -> impl IntoElement {
    each(
        move || {
            row.with(|row| {
                row.as_ref()
                    .and_then(|row| McpAppRow::from_row(row, &conversation))
            })
            .into_iter()
            .collect::<Vec<_>>()
        },
        |request| {
            (
                request.source.environment.0.clone(),
                request.source.thread.0.clone(),
                request.item_id.0.clone(),
                request.app.attachment_id.clone(),
            )
        },
        move |row, _| {
            let client = crate::runtime::rt().backend().client()?;
            Some(guest::mcp_app(row, client, awaiting))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::rc::Rc;
    use t3_client::thread_views::messages_timeline::{
        MessagesTimelineRowsInput, derive_messages_timeline_rows,
    };
    use t3_client::types::EnvironmentId;
    use t3_client::view_logic::session::{
        TimelineEntriesInput, derive_timeline_entries_from_visible_turn_items_with_state,
    };

    #[test]
    fn inherited_apps_retain_source_scope_revision_and_the_guarded_asset_intent() {
        let projected_item = serde_json::from_value(json!({
            "position":0,"visibility":"inherited","sourceThreadId":"original","sourceItemId":"call",
            "item":{"id":"call","threadId":"original","runId":null,"nodeId":null,"providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"completed",
            "title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-11-14T12:00:00Z",
            "type":"dynamic_tool","toolName":"weather.lookup","input":{},"output":{"t3McpApp":{
                "attachmentId":"app","server":"weather","tool":"lookup","resourceUri":"ui://weather/card"
            },"result":{"content":[]}}}
        })).expect("stored projection");
        let html_item = serde_json::from_value(json!({
            "position":1,"visibility":"local","sourceThreadId":"fork","sourceItemId":"html",
            "item":{"id":"html","threadId":"fork","runId":null,"nodeId":null,"providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,"status":"completed",
            "title":null,"startedAt":null,"completedAt":null,"updatedAt":"2026-11-14T12:01:00Z",
            "type":"dynamic_tool","toolName":"html_render","input":{},"output":{"htmlRender":{
                "attachmentId":"page","title":"Settings","height":420
            }}}
        })).expect("stored HTML projection");
        let input = TimelineEntriesInput {
            visible_turn_items: vec![Rc::new(projected_item), Rc::new(html_item)],
            ..Default::default()
        };
        let entries = derive_timeline_entries_from_visible_turn_items_with_state(input, None);
        let rows = derive_messages_timeline_rows(&MessagesTimelineRowsInput {
            timeline_entries: entries.entries.as_ref().clone(),
            ..Default::default()
        });
        let conversation = ThreadKey {
            environment: EnvironmentId("remote".into()),
            thread: ThreadId("fork".into()),
        };
        let row = rows
            .iter()
            .find_map(|row| McpAppRow::from_row(row, &conversation))
            .expect("actual client MCP row");
        assert_eq!(row.source.thread.0, "original");
        assert_eq!(row.source.environment.0, "remote");
        assert_eq!(row.conversation, conversation);
        assert_eq!(row.item_id.0, "call");
        assert_eq!(row.revision, "2026-11-14T12:00:00Z");
        assert_eq!(
            serde_json::to_value(row.resource).expect("asset")["renderIntent"],
            "mcp-app"
        );
        let html = rows
            .iter()
            .find_map(|row| HtmlRenderRow::from_row(row, &conversation))
            .expect("actual client HTML row");
        assert_eq!(html.thread, conversation);
        assert_eq!(html.reference.title, "Settings");
        let resource = serde_json::to_value(html.resource).expect("HTML asset");
        assert_eq!(resource["attachmentId"], "page");
        assert_eq!(resource["renderIntent"], "html-render");
        let wrong = Rc::new(MessagesTimelineRow {
            id: "sent".into(),
            created_at: None,
            continues_work_log: None,
            content: MessagesTimelineRowContent::SentMessage { text: "x".into() },
        });
        assert!(McpAppRow::from_row(&wrong, &conversation).is_none());
        assert!(HtmlRenderRow::from_row(&wrong, &conversation).is_none());
    }
}
