//! The web document shared by the composer, attachments and delivery recovery.
use super::{send::Changes, web_drafts, web_models};
use crate::{
    ClientError,
    platform::{
        Platform, PlatformEvent, StorageArea, StorageCondition, StorageTransaction, StorageWrite,
    },
    thread_views::drafts::{
        DraftFormat, SavedDraftDocument, WebDraftPersistence, merge_web_states,
        merge_web_states_for_save, storage_key, web_has_user_content,
    },
    types::ThreadKey,
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, lock::Mutex, stream::LocalBoxStream};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
};

#[derive(Clone, Debug)]
pub struct ComposerDraftView {
    pub draft_key: String,
    pub revision: u64,
    pub prompt: Rc<str>,
    pub cursor: usize,
    pub loaded: bool,
    pub writable: bool,
    pub error: Option<Rc<ClientError>>,
}

impl PartialEq for ComposerDraftView {
    fn eq(&self, other: &Self) -> bool {
        self.draft_key == other.draft_key
            && self.revision == other.revision
            && self.prompt == other.prompt
            && self.cursor == other.cursor
            && self.loaded == other.loaded
            && self.writable == other.writable
            && match (&self.error, &other.error) {
                (None, None) => true,
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                _ => false,
            }
    }
}

pub fn draft_key(key: &ThreadKey) -> String {
    format!("{}:{}", key.environment.0, key.thread.0)
}

struct ObservedDraft {
    view: Rc<ComposerDraftView>,
    prompt_revision: u64,
}

#[derive(Default)]
struct EditorTarget {
    answer: Option<String>,
    epoch: u64,
}

pub struct ComposerDraftService<P: Platform> {
    platform: Rc<P>,
    document: Rc<RefCell<Value>>,
    baseline: RefCell<SavedDraftDocument>,
    baseline_live: RefCell<Value>,
    locally_saved_drafts: RefCell<BTreeSet<String>>,
    open_routes: RefCell<BTreeMap<String, Weak<()>>>,
    views: RefCell<BTreeMap<String, ObservedDraft>>,
    revisions: RefCell<BTreeMap<String, u64>>,
    editor_targets: RefCell<BTreeMap<ThreadKey, EditorTarget>>,
    loaded: Cell<bool>,
    dirty: Cell<bool>,
    deadline: Cell<Option<u64>>,
    error: RefCell<Option<Rc<ClientError>>>,
    writing: Mutex<()>,
    changes: Changes,
}

fn empty() -> SavedDraftDocument {
    SavedDraftDocument::decode_web(br#"{"version":9,"state":{"draftsByThreadKey":{},"draftThreadsByThreadKey":{},"logicalProjectDraftThreadKeyByLogicalProjectKey":{}}}"#)
        .expect("canonical empty web draft")
}

// Persisted picks contain metadata only. When reloading after a storage
// notification, carry the current session's bytes for the files still present.
fn retain_picked_file_bytes(hydrated: &mut Value, live: &Value) {
    if let Some(drafts) = hydrated["draftsByThreadKey"].as_object_mut() {
        for (key, draft) in drafts {
            let live_files = live["draftsByThreadKey"][key]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| Some((file["id"].as_str()?, file["dataUrl"].as_str()?)))
                .collect::<BTreeMap<_, _>>();
            if let Some(files) = draft["files"].as_array_mut() {
                for file in files {
                    if file["restoredFromRewind"] != true
                        && !file["dataUrl"].is_string()
                        && let Some(bytes) = file["id"].as_str().and_then(|id| live_files.get(id))
                    {
                        file["dataUrl"] = Value::from(*bytes);
                    }
                }
            }
        }
    }
}
/// Storage leaves out a draft that holds nothing to store, such as one whose whole prompt was
/// deleted. What is held of it in `held`, the records an undo needs, stays: `unstored` says
/// storage left it out before as well, so nothing else removed it.
fn keep_unstored(hydrated: &mut Value, held: &Value, unstored: impl Fn(&str) -> bool) {
    let Some(drafts) = hydrated["draftsByThreadKey"].as_object_mut() else {
        return;
    };
    for (key, draft) in held["draftsByThreadKey"].as_object().into_iter().flatten() {
        if !drafts.contains_key(key) && unstored(key) {
            drafts.insert(key.clone(), draft.clone());
        }
    }
}
struct DraftAttachmentOwner<P: Platform> {
    drafts: Rc<ComposerDraftService<P>>,
    key: String,
    active: Rc<Cell<bool>>,
}
impl<P: Platform + 'static> super::attachment_intake::AttachmentDraftOwner
    for DraftAttachmentOwner<P>
{
    fn writable(&self) -> bool {
        self.active.get() && self.drafts.writable()
    }
    fn changed(&self) {
        if self.active.get() && self.drafts.writable() {
            self.drafts.attachment_changed(&self.key);
        }
    }
}

/// The normalized saved row remaining after a stash.
pub(super) struct StashCleanup(Option<Value>);

fn replace_stash_draft_row(state: &mut Value, id: &str, row: Option<Value>) {
    if let Some(drafts) = state["draftsByThreadKey"].as_object_mut() {
        match row {
            Some(row) => drafts.insert(id.to_owned(), row),
            None => drafts.remove(id),
        };
    }
}

impl<P: Platform + 'static> ComposerDraftService<P> {
    pub fn new(platform: Rc<P>) -> Self {
        let baseline = empty();
        Self {
            platform,
            document: Rc::new(RefCell::new(baseline.state().clone())),
            baseline_live: RefCell::new(baseline.state().clone()),
            baseline: RefCell::new(baseline),
            locally_saved_drafts: RefCell::default(),
            open_routes: RefCell::default(),
            views: RefCell::default(),
            revisions: RefCell::default(),
            editor_targets: RefCell::default(),
            loaded: Cell::new(false),
            dirty: Cell::new(false),
            deadline: Cell::new(None),
            error: RefCell::new(None),
            writing: Mutex::new(()),
            changes: Changes::default(),
        }
    }

    pub(crate) fn hold_draft_route(&self, id: &str) -> Rc<()> {
        let mut routes = self.open_routes.borrow_mut();
        routes.retain(|_, lifetime| lifetime.strong_count() > 0);
        routes.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let route = Rc::new(());
            routes.insert(id.into(), Rc::downgrade(&route));
            route
        })
    }

    fn retain_route_sessions(&self, hydrated: &mut Value, live: &Value) {
        let mut routes = self.open_routes.borrow_mut();
        routes.retain(|_, lifetime| lifetime.strong_count() > 0);
        let baseline_live = self.baseline_live.borrow();
        let baseline = self.baseline.borrow();
        for (id, session) in live["draftThreadsByThreadKey"]
            .as_object()
            .into_iter()
            .flatten()
        {
            // Once a route's session is kept in memory, navigation can return to it
            // for the rest of this window's lifetime.
            let retained = baseline_live["draftThreadsByThreadKey"].get(id).is_some()
                && baseline.state()["draftThreadsByThreadKey"]
                    .get(id)
                    .is_none();
            if (routes.contains_key(id) || retained)
                && session.is_object()
                && session["promotedTo"].is_null()
                && hydrated["draftThreadsByThreadKey"].get(id).is_none()
                && hydrated["promotedDraftRedirects"].get(id).is_none()
            {
                // Keep the route's metadata. An omitted or cleared draft
                // must never bring back its old prompt.
                hydrated["draftThreadsByThreadKey"][id] = session.clone();
                if let Some(draft) = live["draftsByThreadKey"].get(id)
                    && !web_has_user_content(draft)
                    && hydrated["draftsByThreadKey"].get(id).is_none()
                {
                    hydrated["draftsByThreadKey"][id] = draft.clone();
                }
            }
        }
    }

    pub fn document(&self) -> Rc<RefCell<Value>> {
        self.document.clone()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.changes.subscribe()
    }
    pub fn loaded(&self) -> bool {
        self.loaded.get()
    }
    pub fn writable(&self) -> bool {
        self.loaded.get() && self.error.borrow().is_none()
    }
    pub(crate) fn attachment_owner(
        self: &Rc<Self>,
        key: String,
        active: Rc<Cell<bool>>,
    ) -> Rc<dyn super::attachment_intake::AttachmentDraftOwner> {
        Rc::new(DraftAttachmentOwner {
            drafts: self.clone(),
            key,
            active,
        })
    }
    pub(crate) fn attachment_changed(&self, key: &str) {
        *self.revisions.borrow_mut().entry(key.into()).or_default() += 1;
        self.refresh_observed_draft(key);
        self.dirty.set(true);
        self.deadline
            .set(Some(self.platform.monotonic_ms().saturating_add(300)));
        self.changes.notify();
    }
    pub(super) fn record_error(&self, error: ClientError) {
        *self.error.borrow_mut() = Some(Rc::new(error));
        self.changes.notify();
    }

    pub fn view(&self, key: &ThreadKey) -> Rc<ComposerDraftView> {
        self.view_key(&self.editor_draft_key(key))
    }
    pub fn editor_draft_key(&self, key: &ThreadKey) -> String {
        self.editor_targets
            .borrow()
            .get(key)
            .and_then(|target| target.answer.clone())
            .unwrap_or_else(|| self.thread_draft_key(key))
    }
    pub fn editor_target_epoch(&self, key: &ThreadKey) -> u64 {
        self.editor_targets
            .borrow()
            .get(key)
            .map_or(0, |target| target.epoch)
    }

    pub(crate) fn set_editor_target(&self, key: &ThreadKey, target: Option<String>) {
        let mut targets = self.editor_targets.borrow_mut();
        if targets.get(key).and_then(|current| current.answer.as_ref()) == target.as_ref() {
            return;
        }
        let current = targets.entry(key.clone()).or_default();
        current.answer = target;
        current.epoch = current.epoch.wrapping_add(1);
        drop(targets);
        self.changes.notify();
    }
    pub fn thread_draft_key(&self, key: &ThreadKey) -> String {
        super::web_sessions::resolve(
            &self.document.borrow(),
            super::web_sessions::Target::Thread(&t3_contracts::environment::ScopedThreadRef {
                environment_id: key.environment.clone(),
                thread_id: key.thread.clone(),
            }),
        )
        .unwrap_or_else(|| draft_key(key))
    }
    pub fn view_key(&self, id: &str) -> Rc<ComposerDraftView> {
        self.observe_draft(id).0
    }

    /// Text and cursor edits have their own revision for recovering a provably unsent prompt.
    pub fn prompt_revision(&self, id: &str) -> u64 {
        self.observe_draft(id).1
    }

    fn observe_draft(&self, id: &str) -> (Rc<ComposerDraftView>, u64) {
        let document = self.document.borrow();
        let draft = &document["draftsByThreadKey"][id];
        let prompt = draft["prompt"].as_str().unwrap_or_default();
        let cursor = draft["cursor"].as_u64().unwrap_or(0) as usize;
        let mut views = self.views.borrow_mut();
        let prior = views.get(id);
        let prompt_revision = prior.map_or(0, |prior| {
            prior.prompt_revision
                + u64::from(prior.view.prompt.as_ref() != prompt || prior.view.cursor != cursor)
        });
        let next = ComposerDraftView {
            draft_key: id.into(),
            revision: *self.revisions.borrow().get(id).unwrap_or(&0),
            prompt: prior
                .filter(|prior| prior.view.prompt.as_ref() == prompt)
                .map_or_else(|| prompt.into(), |prior| prior.view.prompt.clone()),
            cursor,
            loaded: self.loaded.get(),
            writable: self.loaded.get() && self.error.borrow().is_none(),
            error: self.error.borrow().clone(),
        };
        if let Some(prior) = prior.filter(|prior| *prior.view == next) {
            return (prior.view.clone(), prompt_revision);
        }
        let view = Rc::new(next);
        views.insert(
            id.into(),
            ObservedDraft {
                view: view.clone(),
                prompt_revision,
            },
        );
        (view, prompt_revision)
    }

    // A draft's general revision also includes upload and mode changes. Observe each text
    // change even when its editor is unmounted, including an edit that returns to empty.
    fn refresh_observed_draft(&self, id: &str) {
        if self.views.borrow().contains_key(id) {
            self.view_key(id);
        }
    }

    pub fn update(
        &self,
        change: impl FnOnce(&mut Value) -> Result<(), ClientError>,
    ) -> Result<bool, ClientError> {
        if !self.writable() {
            return Err(ClientError::Cancelled);
        }
        let before = self.document.borrow().clone();
        let mut next = before.clone();
        change(&mut next)?;
        if next == before {
            return Ok(false);
        }
        self.baseline
            .borrow()
            .replace_current_web_state(next.clone())?;
        self.replace_document(next);
        self.dirty.set(true);
        self.deadline
            .set(Some(self.platform.monotonic_ms().saturating_add(300)));
        self.changes.notify();
        Ok(true)
    }

    fn replace_document(&self, next: Value) {
        let before = self.document.borrow();
        let mut keys = std::collections::BTreeSet::new();
        for field in ["draftsByThreadKey", "draftThreadsByThreadKey"] {
            for document in [&*before, &next] {
                keys.extend(
                    document[field]
                        .as_object()
                        .into_iter()
                        .flat_map(|drafts| drafts.keys())
                        .cloned(),
                );
            }
        }
        let mut changed = Vec::new();
        for key in keys {
            if ["draftsByThreadKey", "draftThreadsByThreadKey"]
                .iter()
                .any(|field| before[*field].get(&key) != next[*field].get(&key))
            {
                *self.revisions.borrow_mut().entry(key.clone()).or_default() += 1;
                changed.push(key);
            }
        }
        drop(before);
        *self.document.borrow_mut() = next;
        for key in changed {
            self.refresh_observed_draft(&key);
        }
    }

    pub fn set_prompt(
        &self,
        key: &ThreadKey,
        prompt: String,
        cursor: usize,
    ) -> Result<(), ClientError> {
        self.set_prompt_key(&self.editor_draft_key(key), prompt, cursor)
    }
    pub fn set_prompt_key(
        &self,
        id: &str,
        prompt: String,
        cursor: usize,
    ) -> Result<(), ClientError> {
        if !self.writable() {
            return Err(ClientError::Cancelled);
        }
        let id = super::web_sessions::resolve(
            &self.document.borrow(),
            super::web_sessions::Target::Draft(id),
        )
        .ok_or_else(|| ClientError::InvalidPayload("A composer draft is required.".into()))?;
        let cursor = cursor.min(prompt.encode_utf16().count());
        {
            let mut document = self.document.borrow_mut();
            let prior = &document["draftsByThreadKey"][&id];
            if prior["prompt"].as_str().unwrap_or_default() == prompt
                && prior["cursor"].as_u64().unwrap_or(0) == cursor as u64
            {
                return Ok(());
            }
            web_models::set_prompt(&mut document, &id, &prompt);
            if document["draftsByThreadKey"].get(&id).is_some() {
                document["draftsByThreadKey"][&id]["cursor"] = json!(cursor);
            }
        }
        self.attachment_changed(&id);
        Ok(())
    }

    /// The text to insert for a paste of `text` with `html` into `key`'s draft, after the context
    /// records its HTML carries for that text are imported (one atomic update, so a refused import
    /// leaves the drafts as they were). Without usable records the text comes back as it came.
    /// Nothing is kept between pastes. While the editor answers an agent's question, thread
    /// records join the answer's draft and the others the thread's, as `useComposerContextImport`
    /// places them and the answer's send reads them.
    pub fn import_pasted_context(
        &self,
        key: &ThreadKey,
        text: &str,
        html: &str,
    ) -> Result<String, ClientError> {
        let Some(mut pasted) = super::paste_context::plan_paste(text, html, &key.environment)
        else {
            return Ok(text.to_owned());
        };
        // As on the web, a paste never sets what the message replies to.
        pasted.records.retain(|record| {
            !matches!(
                record,
                t3_contracts::composer_context::ComposerContextRecord::Response(_)
            )
        });
        // The editor writes elsewhere only while it answers an agent's question, and an answer
        // carries no machines.
        if self
            .editor_targets
            .borrow()
            .get(key)
            .is_some_and(|target| target.answer.is_some())
        {
            pasted.records.retain(|record| {
                !matches!(
                    record,
                    t3_contracts::composer_context::ComposerContextRecord::Environment(_)
                )
            });
        }
        let (thread_draft, editor_draft) = (self.thread_draft_key(key), self.editor_draft_key(key));
        let mut rewritten = BTreeMap::new();
        self.update(|document| {
            // A thread chip may name only this environment: the client holds no linked ones yet.
            rewritten = super::context_records::import_split_records(
                &*self.platform,
                document,
                &thread_draft,
                &editor_draft,
                Some(key),
                &pasted.records,
                &[],
            )?;
            Ok(())
        })?;
        Ok(pasted.rewrite(text, &rewritten))
    }

    pub fn clear_revision(&self, key: &ThreadKey, revision: u64) -> Result<bool, ClientError> {
        self.clear_key_revision(&self.thread_draft_key(key), revision)
    }
    pub fn clear_key_revision(&self, id: &str, revision: u64) -> Result<bool, ClientError> {
        if self.view_key(id).revision != revision {
            return Ok(false);
        }
        self.update(|document| {
            web_models::clear_content(document, id);
            Ok(())
        })
    }

    pub(super) fn saved_stash_draft(&self, id: &str) -> Option<Value> {
        self.baseline.borrow().state()["draftsByThreadKey"]
            .get(id)
            .cloned()
    }

    fn replace_saved_baseline(
        &self,
        saved: SavedDraftDocument,
        live: Value,
        local_write: Option<&SavedDraftDocument>,
    ) {
        let mut baseline = self.baseline.borrow_mut();
        let previous = &baseline.state()["draftsByThreadKey"];
        let next = &saved.state()["draftsByThreadKey"];
        let mut locally_saved = self.locally_saved_drafts.borrow_mut();
        locally_saved.retain(|id| previous.get(id) == next.get(id));
        if let Some(local) = local_write {
            let projected = &local.state()["draftsByThreadKey"];
            // The flush replaces only locally changed rows. Readback may include a later
            // write from another window, so also verify that our projected row survived.
            locally_saved.extend(
                live["draftsByThreadKey"]
                    .as_object()
                    .into_iter()
                    .flat_map(|drafts| drafts.keys())
                    .filter(|id| {
                        previous.get(*id) != next.get(*id) && projected.get(*id) == next.get(*id)
                    })
                    .cloned(),
            );
        }
        *self.baseline_live.borrow_mut() = live;
        *baseline = saved;
    }

    /// Stage removal of the saved draft content in the same transaction as the stash.
    /// Hold the draft writer through the commit and in-memory edit so a local flush cannot
    /// put the old draft back. The storage condition covers writes from other windows.
    /// Once the transaction commits, pass the returned cleanup to
    /// [`Self::stash_cleanup_committed`].
    pub(super) async fn prepare_stash_cleanup(
        &self,
        id: &str,
        expected_draft: &mut Option<Value>,
        first_capture: Option<&Value>,
    ) -> Result<
        (
            futures::lock::MutexGuard<'_, ()>,
            StorageTransaction,
            StashCleanup,
        ),
        ClientError,
    > {
        let guard = self.writing.lock().await;
        let key = storage_key(DraftFormat::Web);
        let expected = self
            .platform
            .get(StorageArea::Ordinary, key.clone())
            .await?;
        let now = crate::time::iso_from_epoch_ms(self.platform.now_epoch_ms());
        let stored = expected
            .as_deref()
            .map(SavedDraftDocument::decode_web)
            .transpose()?
            .unwrap_or_else(empty)
            .migrate_web(&now)?;
        let saved = stored.state()["draftsByThreadKey"].get(id);
        // A local flush can save the captured edit while the stash is waiting. Only the
        // first attempt may advance the expectation, and only to a row this window saved.
        if first_capture.is_some_and(|capture| {
            self.locally_saved_drafts.borrow().contains(id)
                && self.baseline_live.borrow()["draftsByThreadKey"].get(id) == Some(capture)
        }) {
            *expected_draft = self.saved_stash_draft(id);
        }
        if saved != expected_draft.as_ref() {
            return Err(ClientError::Cancelled);
        }

        let mut transaction = StorageTransaction {
            conditions: vec![StorageCondition {
                area: StorageArea::Ordinary,
                key: key.clone(),
                expected,
            }],
            ..Default::default()
        };
        let mut cleanup = StashCleanup(None);
        if saved.is_some() {
            let mut state = stored.state().clone();
            web_models::clear_content(&mut state, id);
            if let Some(draft) = state["draftsByThreadKey"]
                .get_mut(id)
                .and_then(Value::as_object_mut)
            {
                for field in ["images", "persistedAttachments", "nonPersistedImageIds"] {
                    draft.remove(field);
                }
                draft.insert("attachments".into(), json!([]));
                draft.insert("cursor".into(), json!(0));
            }
            let cleared = stored.replace_current_web_state(state)?;
            cleanup = StashCleanup(
                cleared.migrate_web(&now)?.state()["draftsByThreadKey"]
                    .get(id)
                    .cloned(),
            );
            transaction.ordinary.push(StorageWrite {
                key,
                value: Some(cleared.encode_web_record()?),
            });
        }
        Ok((guard, transaction, cleanup))
    }

    /// Use the cleared live capture when it represents the committed row. Hydration can add
    /// fields the capture never held, which would make a reload mistake cleanup for an edit.
    pub(super) fn stash_cleanup_committed(
        &self,
        id: &str,
        StashCleanup(saved): StashCleanup,
        cleared_capture: &Value,
    ) -> Result<(), ClientError> {
        // The atomic cleanup clears the row without pruning its new-thread session.
        let keep_session = BTreeSet::from([id.to_owned()]);
        let projected = web_drafts::normalize_state(
            &web_drafts::partialize_state(cleared_capture, &keep_session),
            &crate::time::iso_from_epoch_ms(self.platform.now_epoch_ms()),
            false,
        );
        let live = if projected["draftsByThreadKey"].get(id) == saved.as_ref() {
            cleared_capture["draftsByThreadKey"].get(id).cloned()
        } else {
            saved
                .as_ref()
                .map(|draft| web_drafts::hydrate_stored(id, draft))
        };
        let mut state = self.baseline.borrow().state().clone();
        replace_stash_draft_row(&mut state, id, saved);
        let next = self.baseline.borrow().replace_current_web_state(state)?;
        *self.baseline.borrow_mut() = next;
        self.locally_saved_drafts.borrow_mut().remove(id);
        replace_stash_draft_row(&mut self.baseline_live.borrow_mut(), id, live);
        Ok(())
    }

    pub async fn load(&self) -> Result<(), ClientError> {
        let _guard = self.writing.lock().await;
        self.reload().await
    }

    async fn reload(&self) -> Result<(), ClientError> {
        let result = async {
            let bytes = self
                .platform
                .get(StorageArea::Ordinary, storage_key(DraftFormat::Web))
                .await?;
            let saved = bytes
                .as_deref()
                .map(SavedDraftDocument::decode_web)
                .transpose()?
                .unwrap_or_else(empty)
                .migrate_web(&crate::time::iso_from_epoch_ms(
                    self.platform.now_epoch_ms(),
                ))?;
            let mut hydrated = saved.state().clone();
            if !self.loaded.get()
                && web_drafts::discard_empty_sessions(&mut hydrated, &BTreeSet::new())
            {
                self.dirty.set(true);
                self.deadline
                    .set(Some(self.platform.monotonic_ms().saturating_add(300)));
            }
            if let Some(drafts) = hydrated["draftsByThreadKey"].as_object_mut() {
                for (key, draft) in drafts {
                    // A draft storage has not changed since is still the one held here, with the
                    // records it keeps for undo.
                    let unchanged =
                        self.baseline.borrow().state()["draftsByThreadKey"].get(key) == Some(draft);
                    *draft = match self.baseline_live.borrow()["draftsByThreadKey"].get(key) {
                        Some(held) if unchanged => held.clone(),
                        _ => web_drafts::hydrate_stored(key, draft),
                    };
                }
            }
            keep_unstored(&mut hydrated, &self.baseline_live.borrow(), |key| {
                self.baseline.borrow().state()["draftsByThreadKey"]
                    .get(key)
                    .is_none()
            });
            self.retain_route_sessions(&mut hydrated, &self.document.borrow());
            retain_picked_file_bytes(&mut hydrated, &self.document.borrow());
            let merged = merge_web_states(
                &hydrated,
                &self.document.borrow(),
                &self.baseline_live.borrow(),
            )?;
            self.replace_saved_baseline(saved, hydrated, None);
            self.replace_document(merged);
            self.loaded.set(true);
            *self.error.borrow_mut() = None;
            Ok::<_, ClientError>(())
        }
        .await;
        if let Err(error) = result {
            *self.error.borrow_mut() = Some(Rc::new(error));
            self.changes.notify();
            return Err(ClientError::InvalidPayload(
                "Unreadable draft document retained for recovery.".into(),
            ));
        }
        self.changes.notify();
        Ok(())
    }

    pub async fn flush(&self) -> Result<bool, ClientError> {
        let _guard = self.writing.lock().await;
        if !self.loaded.get() {
            self.reload().await?;
        }
        if !self.dirty.get() {
            return Ok(false);
        }
        let image_source = self.document.borrow().clone();
        for (key, draft) in image_source["draftsByThreadKey"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let images = draft["images"].as_array().map_or(&[][..], Vec::as_slice);
            if images.is_empty() {
                continue;
            }
            let saved = super::attachment_intake::serialize_composer_images(
                self.platform.as_ref(),
                images,
                draft["persistedAttachments"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice),
            )
            .await;
            let live = self.document.borrow()["draftsByThreadKey"][key].clone();
            let saved = saved
                .into_iter()
                .filter(|image| {
                    live["images"].as_array().is_some_and(|images| {
                        images.iter().any(|current| current["id"] == image["id"])
                    })
                })
                .collect::<Vec<_>>();
            self.update(|document| {
                super::web_content::sync_persisted_attachments(document, key, &saved);
                Ok(())
            })?;
        }
        let captured = self.document.borrow().clone();
        let baseline = self.baseline.borrow().clone();
        // Diff the live projection against what this window actually loaded. A hidden
        // legacy session or in-memory route is not a local delete or insert.
        let durable_sessions = baseline
            .sessions()
            .into_iter()
            .flat_map(|map| map.keys())
            .cloned()
            .collect();
        let projected = web_drafts::partialize_state(&captured, &durable_sessions);
        let projected_baseline =
            web_drafts::partialize_state(&self.baseline_live.borrow(), &durable_sessions);
        let local = baseline.replace_current_web_state(merge_web_states_for_save(
            baseline.state(),
            &projected,
            &projected_baseline,
        )?)?;
        let mut persistence = WebDraftPersistence::new(baseline)?;
        persistence.schedule(local.clone(), self.platform.monotonic_ms())?;
        let written = persistence
            .flush(self.platform.as_ref(), storage_key(DraftFormat::Web))
            .await?;
        let saved = self
            .platform
            .get(StorageArea::Ordinary, storage_key(DraftFormat::Web))
            .await?
            .ok_or_else(|| {
                ClientError::InvalidPayload("The saved composer draft is missing.".into())
            })?;
        let saved = SavedDraftDocument::decode_web(&saved)?;
        let current = self.document.borrow().clone();
        let mut hydrated = saved.state().clone();
        // What this write stores: the persistence normalizes the drafts it is given.
        let stored = local.migrate_web("1970-01-01T00:00:00.000Z")?;
        if let Some(drafts) = hydrated["draftsByThreadKey"].as_object_mut() {
            for (key, draft) in drafts {
                *draft = if stored.state()["draftsByThreadKey"].get(key) == Some(draft) {
                    captured["draftsByThreadKey"][key.as_str()].clone()
                } else {
                    web_drafts::hydrate_stored(key, draft)
                };
            }
        }
        keep_unstored(&mut hydrated, &captured, |key| {
            // A discarded new-thread session takes its draft with it.
            stored.state()["draftsByThreadKey"].get(key).is_none()
                && (captured["draftThreadsByThreadKey"].get(key).is_none()
                    || stored.state()["draftThreadsByThreadKey"].get(key).is_some())
        });
        self.retain_route_sessions(&mut hydrated, &captured);
        retain_picked_file_bytes(&mut hydrated, &captured);
        let merged = merge_web_states(&hydrated, &current, &captured)?;
        self.dirty.set(current != captured);
        self.deadline.set(
            self.dirty
                .get()
                .then(|| self.platform.monotonic_ms().saturating_add(300)),
        );
        self.replace_document(merged);
        self.replace_saved_baseline(saved, hydrated, Some(&stored));
        *self.error.borrow_mut() = None;
        self.changes.notify();
        Ok(written)
    }

    pub fn run(self: Rc<Self>) -> LocalBoxFuture<'static, ()> {
        async move {
            let _ = self.load().await;
            let mut changes = self.changes();
            let mut events = self.platform.events().chain(futures::stream::pending());
            loop {
                let timer = match self.deadline.get() {
                    Some(deadline) => self.platform.sleep(deadline.saturating_sub(self.platform.monotonic_ms())),
                    None => futures::future::pending().boxed_local(),
                };
                let flush = futures::select_biased! {
                    _ = changes.next().fuse() => false,
                    _ = timer.fuse() => true,
                    event = events.next().fuse() => match event {
                        Some(PlatformEvent::StorageChanged(key)) if key == storage_key(DraftFormat::Web) => {
                            let _ = self.load().await; false
                        },
                        Some(PlatformEvent::Suspended | PlatformEvent::Foreground) => true,
                        _ => false,
                    },
                };
                if flush && let Err(error) = self.flush().await {
                    *self.error.borrow_mut() = Some(Rc::new(error));
                    self.deadline.set(None);
                    self.changes.notify();
                }
            }
        }.boxed_local()
    }
}

#[cfg(test)]
mod editor_target_tests {
    use super::*;

    #[test]
    fn mounts_hold_only_live_unpromoted_routes_and_empty_draft_rows() {
        let service = ComposerDraftService::new(Rc::new(crate::testing::FakePlatform::default()));
        let id = "open-draft";
        drop(service.hold_draft_route("closed"));
        let _route = service.hold_draft_route(id);
        assert!(!service.open_routes.borrow().contains_key("closed"));
        drop(service.hold_draft_route(id));
        let mut live = empty().state().clone();
        let mut hydrated = live.clone();
        service.retain_route_sessions(&mut hydrated, &live);
        assert!(hydrated["draftThreadsByThreadKey"].get(id).is_none());

        live["draftThreadsByThreadKey"][id] =
            json!({"environmentId":"env","threadId":"reserved","projectId":"project"});
        live["draftsByThreadKey"][id] = json!({"runtimeMode":"full-access"});
        hydrated["draftsByThreadKey"][id] = json!({"prompt":"Newer remote draft"});
        service.retain_route_sessions(&mut hydrated, &live);
        assert_eq!(
            hydrated["draftsByThreadKey"][id]["prompt"],
            "Newer remote draft"
        );
        assert_eq!(
            hydrated["draftThreadsByThreadKey"][id]["threadId"],
            "reserved"
        );

        let mut hydrated = empty().state().clone();
        live["draftThreadsByThreadKey"][id]["promotedTo"] =
            json!({"environmentId":"env","threadId":"promoting"});
        service.retain_route_sessions(&mut hydrated, &live);
        assert!(hydrated["draftThreadsByThreadKey"].get(id).is_none());
    }

    #[test]
    fn entering_the_same_answer_again_has_a_new_target_epoch() {
        let service = ComposerDraftService::new(Rc::new(crate::testing::FakePlatform::default()));
        let key = ThreadKey {
            environment: crate::types::EnvironmentId("machine".into()),
            thread: crate::types::ThreadId("thread".into()),
        };
        service.set_editor_target(&key, Some("answer-a".into()));
        let epoch = service.editor_target_epoch(&key);
        service.set_editor_target(&key, Some("answer-a".into()));
        assert_eq!(service.editor_target_epoch(&key), epoch);
        service.set_editor_target(&key, Some("answer-b".into()));
        service.set_editor_target(&key, Some("answer-a".into()));
        assert_eq!(service.editor_draft_key(&key), "answer-a");
        assert_ne!(service.editor_target_epoch(&key), epoch);
    }
}
