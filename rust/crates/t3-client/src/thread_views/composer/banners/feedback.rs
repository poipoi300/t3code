//! Codex `/feedback` from the composer: the feedback branch of useComposerSend.ts `onSend`, the
//! per-thread submissions ChatView.tsx keeps, and ComposerFeedback.tsx's banner items.
use super::{BannerAction, BannerGroup, BannerIcon, BannerVariant, ComposerNotice};
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::{MimeData, Platform},
    rpc::{RpcCallError, RpcEndpoint},
    thread_views::{
        composer::send::Changes,
        threads::feedback::{
            FeedbackStatus, FeedbackSubmission, codex_feedback_notice, parse_codex_feedback_command,
        },
    },
    types::ThreadKey,
};
use futures::FutureExt;
use serde_json::Value;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::{MessageId, ThreadId},
    provider::ProviderUploadFeedbackInput,
    rpc::WsProviderUploadFeedbackRpc,
};

const NOTICE_PREFIX: &str = "feedback:";
pub(super) const COPY_ACTION: &str = "copy";

/// ChatView's `feedbackSubmissionsByThreadKey`, kept by the runtime so an upload outlives the view.
#[derive(Default)]
pub(crate) struct FeedbackSubmissions {
    by_thread: RefCell<BTreeMap<ThreadKey, Vec<FeedbackSubmission>>>,
    changes: Changes,
}

pub(crate) type FeedbackStore = Rc<FeedbackSubmissions>;

impl FeedbackSubmissions {
    fn put(&self, key: &ThreadKey, submission: FeedbackSubmission) {
        let mut by_thread = self.by_thread.borrow_mut();
        let entries = by_thread.entry(key.clone()).or_default();
        match entries.iter_mut().find(|entry| entry.id == submission.id) {
            Some(entry) => *entry = submission,
            None => entries.push(submission),
        }
        drop(by_thread);
        self.changes.notify();
    }

    fn remove(&self, key: &ThreadKey, id: &MessageId) {
        if let Some(entries) = self.by_thread.borrow_mut().get_mut(key) {
            entries.retain(|entry| &entry.id != id);
        }
        self.changes.notify();
    }

    pub(super) fn list(&self, key: &ThreadKey) -> Vec<FeedbackSubmission> {
        self.by_thread
            .borrow()
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// `feedbackUploading`: the thread takes no other message until its upload settles.
    pub(super) fn uploading(&self, key: &ThreadKey) -> bool {
        self.by_thread.borrow().get(key).is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.status == FeedbackStatus::Uploading)
        })
    }

    pub(super) fn changes(&self) -> futures::stream::LocalBoxStream<'static, ()> {
        self.changes.subscribe()
    }
}

/// What a composer send becomes once the `/feedback` branch has looked at it.
#[derive(Debug, PartialEq, Eq)]
pub enum FeedbackSend {
    /// Not Codex feedback for this composer: it is sent as a message.
    Message,
    /// Refused before anything was sent; the draft stays. English client text.
    Refused {
        title: String,
        description: Option<String>,
    },
    /// The upload runs on the runtime and its notice is up; the composer clears its draft.
    Started,
}

impl FeedbackSend {
    fn refused(title: &str, description: Option<&str>) -> Self {
        Self::Refused {
            title: title.into(),
            description: description.map(Into::into),
        }
    }
}

/// True while the thread's `/feedback` upload runs; TS disables its send ("Sending feedback").
pub fn feedback_uploading<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
) -> bool {
    runtime.composer_feedback().uploading(key)
}

/// The feedback branch of useComposerSend.ts `onSend`. `text_only` is TS's check that the
/// composer holds no images, files, terminal, review, preview, thread or environment context:
/// nothing but the typed reason and the thread id is sent, and only on this explicit command.
pub fn send_codex_feedback<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
    text: &str,
    text_only: bool,
) -> FeedbackSend {
    let store = runtime.composer_feedback();
    // `feedbackUploadsInFlightRef`: onSend returns before anything else while one runs.
    if store.uploading(key) {
        return FeedbackSend::refused("Sending feedback", None);
    }
    let command = t3_contracts::wire::trim_js(text);
    let Some(reason) = text_only
        .then(|| parse_codex_feedback_command(command))
        .flatten()
    else {
        return FeedbackSend::Message;
    };
    if !selects_codex(runtime, key) {
        return FeedbackSend::Message;
    }
    // onSend returns before the feedback branch when the session cannot operate threads; the
    // message path refuses that send the same way it refuses any other.
    let operates = runtime
        .client(&key.environment)
        .and_then(|client| client.session())
        .and_then(|session| session.grants_scope(AuthEnvironmentScope::OrchestrationOperate));
    if operates != Some(true) {
        return FeedbackSend::Message;
    }
    let snapshot = runtime.store().snapshot();
    let Some(thread) = snapshot
        .environments
        .get(&key.environment)
        .and_then(|environment| environment.threads.get(&key.thread))
    else {
        return start_thread_first();
    };
    let Some(projection) = thread.projection.as_deref() else {
        // `threadDetailLoading`: TS's send waits for the thread's messages.
        return FeedbackSend::refused("Messages loading", None);
    };
    if projection.thread.active_provider_thread_id.is_none() {
        return start_thread_first();
    }
    let binding = match runtime.bind_action(&key.environment, key.clone()) {
        Ok(binding) => binding,
        Err(error) => return FeedbackSend::refused(&error.to_string(), None),
    };
    let id = match crate::operations::allocate_command_id(runtime.platform(), None) {
        Ok(id) => MessageId(id.0),
        Err(error) => return FeedbackSend::refused(&error.to_string(), None),
    };
    let mut submission = FeedbackSubmission {
        id,
        command: command.to_owned(),
        created_at: crate::time::iso_from_epoch_ms(runtime.platform().now_epoch_ms()),
        status: FeedbackStatus::Uploading,
    };
    store.put(key, submission.clone());
    let input = ProviderUploadFeedbackInput {
        thread_id: ThreadId(key.thread.0.clone()),
        reason: reason.map(|reason| Some(reason.to_owned())),
    };
    let upload_runtime = runtime.clone();
    let key = key.clone();
    runtime.spawn(
        async move {
            let result = match binding.endpoint(&upload_runtime, Some(&key)) {
                Ok(endpoint) => endpoint
                    .command::<WsProviderUploadFeedbackRpc>(input)
                    .await
                    .map_err(upload_failure),
                Err(error) => Err(error),
            };
            submission.status = match result {
                Ok(result) => FeedbackStatus::Sent {
                    feedback_id: result.feedback_id,
                },
                Err(ClientError::Cancelled) => FeedbackStatus::Interrupted,
                Err(error) => FeedbackStatus::Failed {
                    error_message: error.to_string(),
                },
            };
            store.put(&key, submission);
        }
        .boxed_local(),
    );
    FeedbackSend::Started
}

fn start_thread_first() -> FeedbackSend {
    FeedbackSend::refused(
        "Start a Codex thread first",
        Some("Send a message before you submit feedback."),
    )
}

/// `ctxSelectedProvider === "codex"`: the driver of the composer's selected instance.
fn selects_codex<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
) -> bool {
    let view = runtime.composer_models(key).snapshot();
    view.providers.iter().any(|provider| {
        provider.snapshot.instance_id == view.selection.instance_id
            && provider.snapshot.driver.0 == "codex"
    })
}

/// A lost reply may have uploaded, a closed session sent nothing, and a refusal reads as
/// `ProviderUploadFeedbackError.message`.
fn upload_failure(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::Unknown => ClientError::DeliveryUnknown,
        RpcCallError::NotSent(ClientError::Disconnected) => ClientError::SessionChanged,
        RpcCallError::Rejected(errors) => {
            let thread = errors.iter().find_map(|error| {
                (error["_tag"] == "ProviderUploadFeedbackError")
                    .then(|| error["threadId"].as_str())
                    .flatten()
            });
            match thread {
                Some(thread) => ClientError::Rejected {
                    message: format!("Failed to upload feedback for thread {thread}."),
                    detail: None,
                },
                None => RpcCallError::<Value>::Rejected(errors).into_client_error(),
            }
        }
        other => other.into_client_error(),
    }
}

/// ComposerFeedback.tsx `feedbackBannerItem` for each of the thread's submissions, in order.
pub(super) fn notices(store: &FeedbackSubmissions, key: &ThreadKey) -> Vec<ComposerNotice> {
    store
        .list(key)
        .into_iter()
        .filter_map(|submission| {
            let (title, description) = codex_feedback_notice(&submission)?;
            Some(ComposerNotice {
                id: format!("{NOTICE_PREFIX}{}", submission.id.0),
                variant: match submission.status {
                    FeedbackStatus::Failed { .. } => BannerVariant::Error,
                    FeedbackStatus::Sent { .. } => BannerVariant::Success,
                    _ => BannerVariant::Info,
                },
                group: BannerGroup::Attention,
                title: title.into(),
                title_template: title,
                title_arguments: BTreeMap::new(),
                icon: BannerIcon::Feedback,
                description,
                description_is_key: false,
                actions: match submission.status {
                    FeedbackStatus::Sent { .. } => vec![BannerAction {
                        id: COPY_ACTION.into(),
                        label: "Copy ID".into(),
                    }],
                    _ => vec![],
                },
                dismiss_label: (submission.status != FeedbackStatus::Uploading)
                    .then(|| "Dismiss feedback notice".into()),
            })
        })
        .collect()
}

/// The feedback notice `notice_id` names on this thread, if it is one.
fn submission(
    store: &FeedbackSubmissions,
    key: &ThreadKey,
    notice_id: &str,
) -> Option<FeedbackSubmission> {
    let id = notice_id.strip_prefix(NOTICE_PREFIX)?;
    store.list(key).into_iter().find(|entry| entry.id.0 == id)
}

/// A feedback notice's action: Dismiss drops the submission, Copy ID writes the Codex thread id.
/// `None` when `notice_id` is not this thread's feedback notice.
pub(super) async fn invoke<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
    notice_id: &str,
    action_id: &str,
) -> Option<Result<(), ClientError>> {
    let store = runtime.composer_feedback();
    let submission = submission(&store, key, notice_id)?;
    Some(match (action_id, &submission.status) {
        ("dismiss", status) if *status != FeedbackStatus::Uploading => {
            store.remove(key, &submission.id);
            Ok(())
        }
        (COPY_ACTION, FeedbackStatus::Sent { feedback_id }) => runtime
            .platform()
            .clipboard_write(vec![MimeData {
                mime: "text/plain".into(),
                bytes: feedback_id.clone().into_bytes(),
            }])
            .await
            .map_err(|error| ClientError::Rejected {
                message: "Could not copy thread ID".into(),
                detail: Some(error.to_string()),
            }),
        _ => Err(ClientError::Cancelled),
    })
}

#[cfg(test)]
#[path = "feedback_tests.rs"]
mod tests;
