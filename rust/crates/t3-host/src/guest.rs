//! Guest token issuance/authorization belongs to t3-cloud::guest::GuestSharing.
//! These are the unowned, transport-neutral guest view projections.
mod images;

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::Stream;
use std::{
    collections::VecDeque,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
};
pub use t3_cloud::Secret as GuestToken;
pub use t3_cloud::guest::GuestSharing;
use t3_cloud::{
    Result as GuestResult,
    guest::{GuestEvents, GuestFailure},
};
use t3_contracts::{
    base_schemas::{GuestShareId, ThreadId, TurnItemId},
    chat_attachment::ChatAttachment,
    guest_share::ThreadGuestMessageStatus,
    guest_stream::GuestStreamEvent,
    orchestration_v2::{
        OrchestrationV2CommandOutputFrame, OrchestrationV2GetTurnItemResult,
        OrchestrationV2ThreadHistoryPage, OrchestrationV2TurnItem,
    },
};
use t3_contracts::{
    guest_stream::{GuestShareView, GuestThreadModel},
    model_selection::ModelSelection,
    orchestration_v2::OrchestrationV2AppThread,
    server::ServerProvider,
};
use t3_workspace::contained_files::ContainedFiles;

pub type CommandOutput =
    Pin<Box<dyn Stream<Item = GuestResult<OrchestrationV2CommandOutputFrame>> + Send>>;
#[derive(Debug, Clone)]
pub struct RenderAttachment {
    pub attachment_id: String,
    pub title: String,
}
#[derive(Debug, Clone)]
pub struct GuestFile {
    pub path: PathBuf,
    pub attachment: ChatAttachment,
}
#[derive(Debug, Clone)]
pub struct GuestRender {
    pub path: PathBuf,
    pub title: String,
}
/// An image an agent reply shows, already open: the handle whose bytes were checked.
#[derive(Debug)]
pub struct GuestMedia {
    pub file: File,
    pub size: u64,
    pub mime_type: &'static str,
}
#[derive(Debug, Clone)]
pub struct GuestUpload {
    pub name: String,
    pub content_type: String,
    pub path: PathBuf,
}
#[async_trait]
pub trait GuestUploadStore: Send + Sync {
    /// Copy at most draft.size bytes through the attachment owner. Clean a partial copy on cancellation.
    async fn store(
        &self,
        thread: &ThreadId,
        draft: &t3_cloud::guest::AttachmentDraft,
        source: &Path,
    ) -> GuestResult<ChatAttachment>;
    fn remove(&self, attachment: &ChatAttachment);
}

#[async_trait]
pub trait GuestContent: Send + Sync {
    /// Dispatch atomically: recheck enabled/host/expiry/share identity and pending file/message limits.
    /// This and every other method with a body refuses until the host serves it.
    async fn submit(
        &self,
        _command: t3_contracts::orchestration_v2::InternalCommandThreadGuestMessageSubmit,
    ) -> GuestResult<()> {
        Err(unavailable())
    }
    async fn thread(&self, thread: &ThreadId) -> GuestResult<OrchestrationV2AppThread>;
    async fn item(
        &self,
        _thread: &ThreadId,
        _item: &TurnItemId,
    ) -> GuestResult<Option<OrchestrationV2TurnItem>> {
        Err(unavailable())
    }
    /// Apply the existing orchestration wire/detail projector; file diffs stay omitted.
    fn project_item(&self, _item: &mut OrchestrationV2TurnItem, _detail: bool) -> GuestResult<()> {
        Err(unavailable())
    }
    async fn history(
        &self,
        thread: &ThreadId,
        cursor: &str,
    ) -> GuestResult<OrchestrationV2ThreadHistoryPage>;
    async fn command_output(
        &self,
        _thread: &ThreadId,
        _item: &TurnItemId,
    ) -> GuestResult<CommandOutput> {
        Err(unavailable())
    }
    async fn message_attachment(
        &self,
        thread: &ThreadId,
        id: &str,
        include_fork: bool,
    ) -> GuestResult<Option<ChatAttachment>>;
    /// Resolve through the owning attachment store, including its ID/path validation.
    fn attachment_path(&self, attachment: &ChatAttachment) -> GuestResult<PathBuf>;
    fn render_attachment(
        &self,
        _thread: &ThreadId,
        _item: &OrchestrationV2TurnItem,
    ) -> GuestResult<Option<(RenderAttachment, PathBuf)>> {
        Ok(None)
    }
    /// The host paths of the images a reply shows, markdown and HTML; `streaming` while the reply
    /// is still arriving.
    fn host_image_paths(&self, markdown: &str, streaming: bool) -> Vec<String> {
        images::image_paths(markdown, streaming)
    }
}
struct Session {
    id: ThreadId,
    thread: OrchestrationV2AppThread,
    share: GuestShareId,
}
struct Reply {
    key: String,
    text: String,
    /// Still arriving: the page reads its open end differently.
    streaming: bool,
    sources: OnceLock<Vec<String>>,
}
struct Sent {
    share: GuestShareId,
    open_streams: usize,
    replies: Vec<Arc<Reply>>,
}
type SentReplies = Arc<Mutex<VecDeque<Sent>>>;
pub struct GuestShareContent {
    sharing: Arc<GuestSharing>,
    content: Arc<dyn GuestContent>,
    sent: SentReplies,
}
fn denied(reason: GuestFailure) -> t3_cloud::Error {
    t3_cloud::Error::Guest(reason)
}
fn unavailable() -> t3_cloud::Error {
    denied(GuestFailure::Unavailable)
}
impl GuestShareContent {
    pub fn new(sharing: Arc<GuestSharing>, content: Arc<dyn GuestContent>) -> Self {
        Self {
            sharing,
            content,
            sent: Arc::new(Mutex::new(VecDeque::new())),
        }
    }
    async fn authorize(&self, session: &GuestToken) -> GuestResult<Session> {
        self.sharing.check(session).await?;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Claims {
            kind: String,
            thread_id: ThreadId,
            share_id: GuestShareId,
        }
        let payload = session.expose().split('.').next().ok_or_else(unavailable)?;
        let claims: Claims =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).map_err(|_| unavailable())?)
                .map_err(|_| unavailable())?;
        if claims.kind != "session" {
            return Err(unavailable());
        }
        self.context(claims.thread_id, claims.share_id).await
    }
    /// The thread a verified claim names, if it is still that thread's open, redeemed share.
    async fn context(&self, thread_id: ThreadId, share_id: GuestShareId) -> GuestResult<Session> {
        let thread = self.content.thread(&thread_id).await?;
        if thread.id != t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(thread_id.clone())
            || thread.archived_at.is_some()
            || thread.deleted_at.is_some()
            || thread
                .guest_share
                .as_ref()
                .and_then(Option::as_ref)
                .is_none_or(|share| share.id != share_id || share.guest_name.is_none())
        {
            return Err(denied(GuestFailure::Inactive));
        }
        Ok(Session {
            id: thread_id,
            thread,
            share: share_id,
        })
    }
    pub async fn session(&self, session: &GuestToken) -> GuestResult<()> {
        self.authorize(session).await.map(|_| ())
    }
    pub async fn submit(
        &self,
        session: &GuestToken,
        request: t3_contracts::guest_share::GuestSubmitRequest,
        uploads: &[GuestUpload],
        store: &dyn GuestUploadStore,
    ) -> GuestResult<()> {
        let context = self.authorize(session).await?;
        if request.share_id != context.share {
            return Err(denied(GuestFailure::StalePage));
        }
        if request.text.0.is_empty() && uploads.is_empty() {
            return Err(denied(GuestFailure::Empty));
        }
        if request.text.0.encode_utf16().count()
            > t3_contracts::guest_share::GUEST_MESSAGE_MAX_LENGTH
        {
            return Err(denied(GuestFailure::Rejected));
        }
        if uploads.len() > t3_contracts::guest_share::GUEST_MESSAGE_MAX_ATTACHMENTS {
            return Err(denied(GuestFailure::TooManyFiles));
        }
        let mut inspected = Vec::with_capacity(uploads.len());
        let mut headers = Vec::with_capacity(uploads.len());
        let mut sizes = Vec::with_capacity(uploads.len());
        for upload in uploads {
            let (size, header) = inspect_upload(&upload.path)?;
            sizes.push(size);
            headers.push(header);
        }
        for (index, upload) in uploads.iter().enumerate() {
            inspected.push(t3_cloud::guest::Upload {
                name: &upload.name,
                content_type: &upload.content_type,
                size: sizes[index],
                header: &headers[index],
            });
        }
        let drafts = t3_cloud::guest::classify_uploads(&inspected)?;
        let mut stored = UploadRollback {
            store,
            attachments: Vec::new(),
            committed: false,
        };
        for (upload, draft) in uploads.iter().zip(&drafts) {
            stored
                .attachments
                .push(store.store(&context.id, draft, &upload.path).await?);
        }
        use t3_contracts::base_schemas::{CommandId, GuestMessageId};
        let command = t3_contracts::orchestration_v2::InternalCommandThreadGuestMessageSubmit {
            command_id: CommandId(format!("guest-submit:{}", uuid::Uuid::new_v4())),
            thread_id: context.id,
            share_id: context.share,
            guest_message_id: GuestMessageId(uuid::Uuid::new_v4().to_string()),
            text: request.text.0,
            attachments: (!stored.attachments.is_empty()).then(|| Some(stored.attachments.clone())),
        };
        self.content.submit(command).await?;
        stored.committed = true;
        Ok(())
    }
    async fn thread_item(
        &self,
        session: &GuestToken,
        item_id: &str,
    ) -> GuestResult<(Session, OrchestrationV2TurnItem)> {
        let context = self.authorize(session).await?;
        self.item_of(context, item_id).await
    }
    async fn item_of(
        &self,
        context: Session,
        item_id: &str,
    ) -> GuestResult<(Session, OrchestrationV2TurnItem)> {
        let item = self
            .content
            .item(&context.id, &TurnItemId(item_id.into()))
            .await?
            .ok_or_else(unavailable)?;
        let value = t3_contracts::stored::to_value(&item).map_err(|_| unavailable())?;
        if value["threadId"].as_str() != Some(context.id.0.as_str())
            || value["id"].as_str() != Some(item_id)
        {
            return Err(unavailable());
        }
        Ok((context, item))
    }
    pub async fn item(
        &self,
        session: &GuestToken,
        item_id: &str,
    ) -> GuestResult<OrchestrationV2GetTurnItemResult> {
        let (_, mut item) = self.thread_item(session, item_id).await?;
        let detail = !matches!(item, OrchestrationV2TurnItem::FileChange(_));
        self.content.project_item(&mut item, detail)?;
        Ok(OrchestrationV2GetTurnItemResult { item: Some(item) })
    }
    pub async fn render(&self, session: &GuestToken, item_id: &str) -> GuestResult<GuestRender> {
        let (context, item) = self.thread_item(session, item_id).await?;
        self.page_of(context, item)
    }
    /// A grant to load `item_id` in a frame that sends no cookie, for a live session and an item
    /// that is a page of the shared thread now.
    pub async fn render_grant(
        &self,
        session: &GuestToken,
        share: &GuestShareId,
        item_id: &str,
    ) -> GuestResult<GuestToken> {
        self.render(session, item_id).await?;
        self.sharing.render_grant(session, share, item_id).await
    }
    /// The page `item_id` under a grant, which names its share and item and is checked against the
    /// share as it is now.
    pub async fn render_with_grant(
        &self,
        grant: &GuestToken,
        share: &GuestShareId,
        item_id: &str,
    ) -> GuestResult<GuestRender> {
        let thread = self
            .sharing
            .thread_for_render_grant(grant, share, item_id)
            .await?;
        let context = self.context(thread, share.clone()).await?;
        let (context, item) = self.item_of(context, item_id).await?;
        self.page_of(context, item)
    }
    fn page_of(&self, context: Session, item: OrchestrationV2TurnItem) -> GuestResult<GuestRender> {
        if !matches!(item, OrchestrationV2TurnItem::DynamicTool(_)) {
            return Err(unavailable());
        }
        let (reference, path) = self
            .content
            .render_attachment(&context.id, &item)?
            .ok_or_else(unavailable)?;
        if reference.attachment_id.is_empty() {
            return Err(unavailable());
        }
        Ok(GuestRender {
            path,
            title: reference.title,
        })
    }
    pub async fn history(
        &self,
        session: &GuestToken,
        cursor: &str,
    ) -> GuestResult<OrchestrationV2ThreadHistoryPage> {
        let context = self.authorize(session).await?;
        let page = self.content.history(&context.id, cursor).await?;
        for row in &page.items {
            remember(&self.sent, &context.share, &row.item);
        }
        Ok(page)
    }
    pub async fn attachment(&self, session: &GuestToken, id: &str) -> GuestResult<GuestFile> {
        let context = self.authorize(session).await?;
        let share = context
            .thread
            .guest_share
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or_else(unavailable)?;
        let own = share
            .messages
            .iter()
            .filter(|m| m.status != ThreadGuestMessageStatus::Dismissed)
            .flat_map(|m| {
                m.attachments
                    .as_ref()
                    .and_then(Option::as_ref)
                    .into_iter()
                    .flatten()
            })
            .find(|a| attachment_id(a) == Some(id))
            .cloned();
        let attachment = match own {
            Some(found) => found,
            None => self
                .content
                .message_attachment(&context.id, id, context.thread.forked_from.is_some())
                .await?
                .filter(|a| attachment_id(a) == Some(id))
                .ok_or_else(unavailable)?,
        };
        let path = self.content.attachment_path(&attachment)?;
        if !path.try_exists().map_err(|_| unavailable())? {
            return Err(unavailable());
        }
        Ok(GuestFile { path, attachment })
    }
    pub async fn command_output(
        &self,
        session: &GuestToken,
        item_id: &str,
    ) -> GuestResult<CommandOutput> {
        let (context, item) = self.thread_item(session, item_id).await?;
        if !matches!(item, OrchestrationV2TurnItem::CommandExecution(_)) {
            return Err(unavailable());
        }
        let output = self
            .content
            .command_output(&context.id, &TurnItemId(item_id.into()))
            .await?;
        let sharing = self.sharing.clone();
        let session = session.clone();
        Ok(Box::pin(futures_util::stream::unfold(
            (
                output,
                sharing,
                session,
                tokio::time::interval_at(
                    tokio::time::Instant::now(),
                    std::time::Duration::from_secs(30),
                ),
            ),
            |(mut output, sharing, session, mut interval)| async move {
                use futures_util::StreamExt;
                loop {
                    tokio::select! {
                        biased;
                        _=interval.tick()=>{if sharing.check(&session).await.is_err(){return None;}},
                        frame=output.next()=>{return Some((Ok(frame?.ok()?),(output,sharing,session,interval)));}
                    }
                }
            },
        )))
    }
    pub async fn stream(&self, session: &GuestToken) -> GuestResult<GuestEvents> {
        let context = self.authorize(session).await?;
        let inner = self.sharing.stream(session).await?;
        Ok(Box::pin(RecordedStream {
            inner,
            share: context.share,
            sent: self.sent.clone(),
            started: false,
            finished: false,
        }))
    }
    pub async fn media(&self, session: &GuestToken, path: &Path) -> GuestResult<GuestMedia> {
        let context = self.authorize(session).await?;
        let mime_type = guest_host_image_type(path).ok_or_else(unavailable)?;
        let named = path.to_str().ok_or_else(unavailable)?;
        // The name is checked before the disk is touched, so an answer says nothing about a
        // file no reply shows.
        // Reading a long reply takes a while, so it does not hold up an async worker.
        let (sent, content) = (self.sent.clone(), self.content.clone());
        let (share, asked) = (context.share.clone(), named.to_owned());
        let visible = tokio::task::spawn_blocking(move || {
            visible_image(&sent, &share, &asked, |text, streaming| {
                content.host_image_paths(text, streaming)
            })
        })
        .await
        .map_err(|_| unavailable())?;
        if !visible {
            return Err(unavailable());
        }
        let (file, size) = open_image(path, mime_type).ok_or_else(unavailable)?;
        Ok(GuestMedia {
            file,
            size,
            mime_type,
        })
    }
}
/// The file `path` names, opened once: the handle whose first bytes are the image its name says
/// is the one served, so a file swapped after the check is never read. A linked or hard-linked
/// leaf and anything but a regular file are refused.
fn open_image(path: &Path, mime_type: &str) -> Option<(File, u64)> {
    let parent = t3_workspace::paths::canonicalize(path.parent()?).ok()?;
    let opened = ContainedFiles::new(&parent)
        .open(&parent.join(path.file_name()?))
        .ok()?;
    let stat = opened.stat().ok()?;
    if !stat.regular {
        return None;
    }
    let header = opened.read_at(0, 12).ok()?;
    t3_cloud::guest::image_signature(mime_type, &header).then(|| (opened.into_file(), stat.size))
}
fn visible_image(
    sent: &SentReplies,
    share: &GuestShareId,
    named: &str,
    parse: impl Fn(&str, bool) -> Vec<String>,
) -> bool {
    // Parsing is the slow part, so it runs on the replies' own handles, outside the lock.
    let shows = |reply: &Reply| {
        reply
            .sources
            .get_or_init(|| parse(&reply.text, reply.streaming))
            .iter()
            .any(|source| source == named)
    };
    let replies = |key: Option<&str>| {
        sent.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|r| r.share == *share)
            .map(|r| {
                r.replies
                    .iter()
                    .filter(|reply| key.is_none_or(|key| reply.key == key))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    replies(None).iter().any(|reply| {
        // The reply may have changed or gone while it was parsed, as one still streaming does:
        // only what it says now counts, read once more.
        shows(reply)
            && replies(Some(&reply.key))
                .first()
                .is_some_and(|current| Arc::ptr_eq(current, reply) || shows(current))
    })
}
/// The size and first bytes of a staged file, read from the one handle that is checked: a regular
/// file that is not a link and has no second name, so the bytes judged are the bytes stored.
fn inspect_upload(path: &Path) -> GuestResult<(u64, Vec<u8>)> {
    let refused = || denied(GuestFailure::Rejected);
    let named = std::fs::symlink_metadata(path).map_err(|_| refused())?;
    let mut file = File::open(path).map_err(|_| refused())?;
    let opened = file.metadata().map_err(|_| refused())?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        named.dev() == opened.dev() && named.ino() == opened.ino() && opened.nlink() == 1
    };
    #[cfg(not(unix))]
    let same = true;
    if !named.is_file() || !opened.is_file() || !same {
        return Err(refused());
    }
    let mut header = vec![0_u8; 12];
    let count = file.read(&mut header).map_err(|_| refused())?;
    header.truncate(count);
    Ok((opened.len(), header))
}
struct UploadRollback<'a> {
    store: &'a dyn GuestUploadStore,
    attachments: Vec<ChatAttachment>,
    committed: bool,
}
impl Drop for UploadRollback<'_> {
    fn drop(&mut self) {
        if !self.committed {
            for attachment in &self.attachments {
                self.store.remove(attachment);
            }
        }
    }
}
fn attachment_id(attachment: &ChatAttachment) -> Option<&str> {
    match attachment {
        ChatAttachment::Image(a) => Some(a.id.as_str()),
        ChatAttachment::File(a) => Some(a.id.as_str()),
        ChatAttachment::Unknown(_) => None,
    }
}
pub fn guest_host_image_type(path: &Path) -> Option<&'static str> {
    let text = path.to_str()?;
    if !path.is_absolute() || text.starts_with("\\\\") || text.starts_with("//") {
        return None;
    }
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
fn sent_record<'a>(records: &'a mut VecDeque<Sent>, share: &GuestShareId) -> &'a mut Sent {
    if let Some(index) = records.iter().position(|r| &r.share == share) {
        return &mut records[index];
    }
    records.push_back(Sent {
        share: share.clone(),
        open_streams: 0,
        replies: Vec::new(),
    });
    while records.len() > 64 {
        let Some(index) = records
            .iter()
            .position(|r| r.open_streams == 0 && &r.share != share)
        else {
            break;
        };
        records.remove(index);
    }
    let index = records.len() - 1;
    &mut records[index]
}
fn remember(sent: &SentReplies, share: &GuestShareId, item: &OrchestrationV2TurnItem) {
    if let OrchestrationV2TurnItem::AssistantMessage(item) = item {
        let (
            t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(thread),
            t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(id),
        ) = (&item.thread_id, &item.id)
        else {
            return;
        };
        let key = format!("{}\0{}", thread.0, id.0);
        let (text, streaming) = (&item.text, item.streaming);
        let images = text.contains("![") || text.to_ascii_lowercase().contains("<img");
        let mut records = sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if images {
            let record = sent_record(&mut records, share);
            // A reconnect or a history page sends a reply again: it keeps its parse, and a read
            // in flight keeps its handle.
            if record
                .replies
                .iter()
                .any(|r| r.key == key && r.text == *text && r.streaming == streaming)
            {
                return;
            }
            record.replies.retain(|r| r.key != key);
            record.replies.push(Arc::new(Reply {
                key,
                text: text.clone(),
                streaming,
                sources: OnceLock::new(),
            }));
        } else if let Some(record) = records.iter_mut().find(|r| &r.share == share) {
            record.replies.retain(|r| r.key != key);
        }
    }
}
struct RecordedStream {
    inner: GuestEvents,
    share: GuestShareId,
    sent: SentReplies,
    started: bool,
    finished: bool,
}
impl RecordedStream {
    fn release(&mut self) {
        if self.started {
            let mut records = self
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(record) = records.iter_mut().find(|r| r.share == self.share) {
                record.open_streams = record.open_streams.saturating_sub(1);
            }
            self.started = false;
        }
        self.finished = true;
    }
}
impl Stream for RecordedStream {
    type Item = GuestStreamEvent;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        if !this.started {
            let mut records = this
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sent_record(&mut records, &this.share).open_streams += 1;
            this.started = true;
        }
        let result = this.inner.as_mut().poll_next(cx);
        if let Poll::Ready(Some(GuestStreamEvent::Thread { item })) = &result {
            use t3_contracts::orchestration_v2::{
                OrchestrationV2DomainEvent, OrchestrationV2ThreadStreamItem,
            };
            match item.as_ref() {
                OrchestrationV2ThreadStreamItem::Snapshot(snapshot) => {
                    for row in &snapshot.projection.visible_turn_items {
                        remember(&this.sent, &this.share, &row.item);
                    }
                }
                OrchestrationV2ThreadStreamItem::Event(event) => {
                    if let OrchestrationV2DomainEvent::TurnItemUpdated(event) = &event.event {
                        remember(&this.sent, &this.share, &event.payload);
                    }
                }
                _ => {}
            }
        }
        if matches!(result, Poll::Ready(None | Some(GuestStreamEvent::Ended))) {
            this.release();
        }
        result
    }
}
impl Drop for RecordedStream {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn guest_thread_model(
    selection: &ModelSelection,
    providers: &[ServerProvider],
) -> GuestThreadModel {
    let provider = providers
        .iter()
        .find(|p| p.instance_id == selection.instance_id);
    let model = provider.and_then(|p| p.models.iter().find(|m| m.slug.0 == selection.model));
    GuestThreadModel {
        driver: provider.map(|p| p.driver.clone()),
        name: model.map_or_else(
            || t3_contracts::base_schemas::TrimmedNonEmptyString(selection.model.clone()),
            |m| m.name.clone(),
        ),
        short_name: model.and_then(|m| m.short_name.clone()),
        sub_provider: model.and_then(|m| m.sub_provider.clone()),
    }
}
pub fn guest_share_view(
    thread: &OrchestrationV2AppThread,
    model: GuestThreadModel,
) -> Option<GuestShareView> {
    // Deleting a thread leaves its share on the record, so the share alone does not say it is
    // open. A snapshot can be read after the session check passed.
    if thread.archived_at.is_some() || thread.deleted_at.is_some() {
        return None;
    }
    let share = thread.guest_share.as_ref()?.as_ref()?;
    Some(GuestShareView {
        share_id: share.id.clone(),
        title: thread.title.0.clone(),
        guest_name: share.guest_name.clone()?,
        expires_at: share.expires_at.clone(),
        messages: share.messages.clone(),
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_parsing_does_not_hold_the_shared_reply_mutex() {
        let share = GuestShareId("share".into());
        let sent = Arc::new(Mutex::new(VecDeque::from([Sent {
            share: share.clone(),
            open_streams: 0,
            replies: vec![Arc::new(Reply {
                key: "item".into(),
                text: "![x](/host.png)".into(),
                streaming: false,
                sources: OnceLock::new(),
            })],
        }])));
        assert!(visible_image(&sent, &share, "/host.png", |_, _| {
            assert!(
                sent.try_lock().is_ok(),
                "parsing must not block unrelated shares"
            );
            vec!["/host.png".into()]
        }));
        let edited = Arc::new(Mutex::new(VecDeque::from([Sent {
            share: share.clone(),
            open_streams: 0,
            replies: vec![Arc::new(Reply {
                key: "item".into(),
                text: "![x](/host.png)".into(),
                streaming: false,
                sources: OnceLock::new(),
            })],
        }])));
        assert!(
            !visible_image(&edited, &share, "/host.png", |_, _| {
                edited
                    .try_lock()
                    .expect("parser must run outside the cache lock")[0]
                    .replies
                    .clear();
                vec!["/host.png".into()]
            }),
            "a reply edited during parsing no longer authorizes its old image"
        );
    }
    fn assistant(text: &str) -> OrchestrationV2TurnItem {
        let mut value = include_str!("../../../fixtures/samples/OrchestrationV2TurnItem.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|value| value["type"] == "assistant_message")
            .unwrap();
        value["text"] = text.into();
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_reply_sent_again_unchanged_keeps_its_handle_and_parse() {
        let share = GuestShareId("share".into());
        let sent: SentReplies = Arc::new(Mutex::new(VecDeque::new()));
        let reply = || sent.lock().unwrap()[0].replies[0].clone();
        remember(&sent, &share, &assistant("![x](/host.png)"));
        let first = reply();
        first.sources.set(vec!["/host.png".into()]).unwrap();
        // A reconnect snapshot, a history page or a delta that changes no text.
        remember(&sent, &share, &assistant("![x](/host.png)"));
        assert!(Arc::ptr_eq(&first, &reply()));
        assert!(reply().sources.get().is_some());
        remember(&sent, &share, &assistant("![x](/host.png) more"));
        assert_eq!(reply().text, "![x](/host.png) more");
        assert_eq!(reply().sources.get(), None);
        assert_eq!(sent.lock().unwrap()[0].replies.len(), 1);
        // The same words are read differently while they arrive and once they are finished.
        let before = reply();
        let mut other = assistant("![x](/host.png) more");
        if let OrchestrationV2TurnItem::AssistantMessage(item) = &mut other {
            item.streaming = !before.streaming;
        }
        remember(&sent, &share, &other);
        assert_eq!(reply().streaming, !before.streaming);
    }

    #[test]
    fn a_reply_that_streams_on_while_it_is_parsed_is_judged_by_what_it_says_now() {
        let share = GuestShareId("share".into());
        // What the next delta says, and whether the image is still shown.
        for (next, shown) in [
            ("![x](/host.png) and more words", true),
            ("![x](/other.png)", false),
            ("no image any more", false),
        ] {
            let sent: SentReplies = Arc::new(Mutex::new(VecDeque::new()));
            remember(&sent, &share, &assistant("![x](/host.png)"));
            let parses = std::cell::Cell::new(0);
            let visible = visible_image(&sent, &share, "/host.png", |text, _| {
                // The delta lands during the first parse.
                if parses.replace(parses.get() + 1) == 0 {
                    remember(&sent, &share, &assistant(next));
                }
                if text.contains("(/host.png)") {
                    vec!["/host.png".into()]
                } else {
                    Vec::new()
                }
            });
            assert_eq!(visible, shown, "{next}");
        }
    }

    #[test]
    fn completed_streams_release_cache_pins_and_closed_shares_are_evicted() {
        use futures_util::{FutureExt, StreamExt};
        let sent = Arc::new(Mutex::new(VecDeque::new()));
        let active_id = GuestShareId("active".into());
        let ended_id = GuestShareId("ended".into());
        let mut active = RecordedStream {
            inner: Box::pin(futures_util::stream::pending()),
            share: active_id.clone(),
            sent: sent.clone(),
            started: false,
            finished: false,
        };
        assert!(active.next().now_or_never().is_none());
        let mut ended = RecordedStream {
            inner: Box::pin(futures_util::stream::iter([GuestStreamEvent::Ended])),
            share: ended_id.clone(),
            sent: sent.clone(),
            started: false,
            finished: false,
        };
        assert!(matches!(
            ended.next().now_or_never(),
            Some(Some(GuestStreamEvent::Ended))
        ));
        assert_eq!(
            sent.lock()
                .unwrap()
                .iter()
                .find(|r| r.share == ended_id)
                .unwrap()
                .open_streams,
            0
        );
        for n in 0..65 {
            sent_record(
                &mut sent.lock().unwrap(),
                &GuestShareId(format!("share-{n}")),
            );
        }
        {
            let records = sent.lock().unwrap();
            assert_eq!(records.len(), 64);
            assert!(records.iter().any(|r| r.share == active_id));
            assert!(!records.iter().any(|r| r.share == ended_id));
        }
        drop(ended);
        assert_eq!(
            sent.lock()
                .unwrap()
                .iter()
                .find(|r| r.share == active_id)
                .unwrap()
                .open_streams,
            1
        );
        drop(active);
        assert_eq!(
            sent.lock()
                .unwrap()
                .iter()
                .find(|r| r.share == active_id)
                .unwrap()
                .open_streams,
            0
        );
    }
}
