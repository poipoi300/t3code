//! `/feedback` as useComposerSend.ts sends it and ComposerFeedback.tsx shows it.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    ClientStore,
    composition::Spawner,
    testing::environment::{EnvironmentPlatform, FakeEnvironment, projection},
    thread_views::composer::{banners::ComposerBannersSession, target::ComposerTarget},
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use serde_json::json;
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const UPLOAD: &str = "provider.uploadFeedback";
const OPERATE: &[&str] = &["orchestration:read", "orchestration:operate"];

struct Fixture {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
    key: ThreadKey,
}

fn provider(instance: &str, driver: &str) -> Value {
    json!({
        "instanceId": instance, "driver": driver, "enabled": true, "installed": true,
        "version": "1.0.0", "status": "ready", "auth": {"status": "authenticated"},
        "checkedAt": "2026-06-20T00:00:00Z",
        "models": [{"slug": "fixture-model", "name": "Fixture", "isCustom": false, "capabilities": null}],
        "skills": [], "slashCommands": []
    })
}

impl Fixture {
    /// A Codex thread whose provider thread has started, unless `started` is false.
    fn new(scopes: &[&str], instance: &str, started: bool) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        server.set_permissions(scopes);
        server.register(UPLOAD, crate::testing::CallKind::Unary);
        server.script_clipboard_write(true);
        server.edit_config(|config| {
            config["providers"] = json!([
                provider("codex", "codex"),
                provider("claudeAgent", "claudeAgent")
            ]);
        });
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        let environment = EnvironmentId("env".into());
        let key = ThreadKey {
            environment: environment.clone(),
            thread: ThreadId("thread-1".into()),
        };
        let mut value = projection("thread-1", "Codex thread", json!([]), json!([]));
        value["thread"]["providerInstanceId"] = json!(instance);
        value["thread"]["modelSelection"] =
            json!({"instanceId": instance, "model": "fixture-model"});
        if started {
            value["thread"]["activeProviderThreadId"] = json!("provider-thread-1");
        }
        let thread: t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection =
            serde_json::from_value(value).unwrap();
        let session = runtime.store().session_generation(&environment).unwrap();
        runtime.store().update_thread(&key, session, |state| {
            state.projection = Some(Rc::new(thread));
            true
        });
        Self {
            pool,
            server,
            runtime,
            key,
        }
    }

    fn send(&self, text: &str) -> FeedbackSend {
        send_codex_feedback(&self.runtime, &self.key, text, true)
    }

    fn banners(&self) -> ComposerBannersSession<EnvironmentPlatform> {
        ComposerBannersSession::new(
            self.runtime.clone(),
            self.runtime.platform().clone(),
            ComposerTarget::Thread(self.key.clone()),
        )
    }

    fn feedback_notices(&self) -> Vec<Rc<ComposerNotice>> {
        self.banners()
            .snapshot()
            .into_iter()
            .filter(|notice| notice.id.starts_with(NOTICE_PREFIX))
            .collect()
    }
}

#[test]
fn feedback_uploads_the_reason_and_reports_each_step() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    let reply = fx.server.defer_reply(UPLOAD);
    assert_eq!(
        fx.send("  /Feedback   the diff view froze \n"),
        FeedbackSend::Started
    );
    // The draft clears at once and the thread takes no other message while it uploads.
    assert!(feedback_uploading(&fx.runtime, &fx.key));
    assert_eq!(
        fx.send("an ordinary message"),
        FeedbackSend::Refused {
            title: "Sending feedback".into(),
            description: None
        }
    );
    let notices = fx.feedback_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].title, "Sending feedback to OpenAI...");
    assert_eq!(notices[0].variant, BannerVariant::Info);
    assert_eq!(notices[0].group, BannerGroup::Attention);
    assert_eq!(
        notices[0].dismiss_label, None,
        "an upload cannot be dismissed"
    );
    let uploading = notices[0].id.clone();
    for action in ["dismiss", COPY_ACTION] {
        let refused = fx.pool.run_until(fx.banners().invoke(&uploading, action));
        assert!(
            matches!(refused, Err(ClientError::Cancelled)),
            "{action}: {refused:?}"
        );
    }
    assert_eq!(fx.feedback_notices().len(), 1);
    fx.pool.run_until_stalled();
    assert_eq!(
        fx.server.calls(UPLOAD),
        [json!({"threadId": "thread-1", "reason": "the diff view froze"})]
    );

    reply
        .send(Ok(json!({"feedbackId": "fb-thread-7"})))
        .unwrap();
    fx.pool.run_until_stalled();
    assert!(!feedback_uploading(&fx.runtime, &fx.key));
    let notices = fx.feedback_notices();
    assert_eq!(notices[0].title, "Feedback sent to OpenAI");
    assert_eq!(
        notices[0].description.as_deref(),
        Some("Thread ID: fb-thread-7")
    );
    assert_eq!(notices[0].variant, BannerVariant::Success);
    assert_eq!(notices[0].actions[0].label, "Copy ID");
    assert_eq!(
        notices[0].dismiss_label.as_deref(),
        Some("Dismiss feedback notice")
    );

    let banners = fx.banners();
    let id = notices[0].id.clone();
    fx.pool.run_until(banners.invoke(&id, COPY_ACTION)).unwrap();
    assert_eq!(fx.server.calls("clipboard.write"), [json!("fb-thread-7")]);
    fx.pool.run_until(banners.invoke(&id, "dismiss")).unwrap();
    assert!(fx.feedback_notices().is_empty());
    assert_eq!(fx.server.calls(UPLOAD).len(), 1);
}

#[test]
fn bare_feedback_sends_the_thread_alone() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    fx.server.reply(UPLOAD, Ok(json!({"feedbackId": "fb"})));
    assert_eq!(fx.send("/FEEDBACK"), FeedbackSend::Started);
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(UPLOAD), [json!({"threadId": "thread-1"})]);
}

/// Only a text-only `/feedback` to a Codex selection is feedback; anything else is a message.
#[test]
fn other_sends_stay_messages() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    assert_eq!(
        send_codex_feedback(&fx.runtime, &fx.key, "/feedback slow", false),
        FeedbackSend::Message,
        "an attachment or context makes it a message"
    );
    assert_eq!(fx.send("/feedbacks"), FeedbackSend::Message);
    assert_eq!(fx.send("please /feedback"), FeedbackSend::Message);
    let mut claude = Fixture::new(OPERATE, "claudeAgent", true);
    assert_eq!(claude.send("/feedback slow"), FeedbackSend::Message);
    fx.pool.run_until_stalled();
    claude.pool.run_until_stalled();
    assert!(fx.server.calls(UPLOAD).is_empty());
    assert!(claude.server.calls(UPLOAD).is_empty());
}

#[test]
fn feedback_needs_a_started_codex_thread() {
    let mut fx = Fixture::new(OPERATE, "codex", false);
    assert_eq!(
        fx.send("/feedback slow"),
        FeedbackSend::Refused {
            title: "Start a Codex thread first".into(),
            description: Some("Send a message before you submit feedback.".into()),
        }
    );
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPLOAD).is_empty());
    assert!(fx.feedback_notices().is_empty());
}

/// TS's onSend returns before the feedback branch without `orchestration:operate`.
#[test]
fn a_session_that_cannot_operate_threads_uploads_nothing() {
    let mut fx = Fixture::new(&["orchestration:read"], "codex", true);
    assert_eq!(fx.send("/feedback slow"), FeedbackSend::Message);
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPLOAD).is_empty());
}

#[test]
fn a_refused_upload_reads_as_the_server_error() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    fx.server.reply(
        UPLOAD,
        Err(json!({"_tag": "ProviderUploadFeedbackError", "threadId": "thread-1"})),
    );
    assert_eq!(fx.send("/feedback"), FeedbackSend::Started);
    fx.pool.run_until_stalled();
    let notices = fx.feedback_notices();
    assert_eq!(notices[0].title, "Could not send feedback to OpenAI");
    assert_eq!(
        notices[0].description.as_deref(),
        Some("Failed to upload feedback for thread thread-1.")
    );
    assert_eq!(notices[0].variant, BannerVariant::Error);
    assert!(notices[0].actions.is_empty());
    assert!(!feedback_uploading(&fx.runtime, &fx.key));
}

#[test]
fn a_lost_upload_reply_may_have_applied_and_is_not_sent_again() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    let _held = fx.server.defer_reply(UPLOAD);
    assert_eq!(fx.send("/feedback"), FeedbackSend::Started);
    fx.pool.run_until_stalled();
    fx.server.disconnect_sockets();
    fx.pool.run_until_stalled();
    let notices = fx.feedback_notices();
    assert_eq!(
        notices[0].description.as_deref(),
        Some("Connection lost. The change may not have applied.")
    );
    assert_eq!(fx.server.calls(UPLOAD).len(), 1, "never replayed");
}

#[test]
fn an_upload_whose_session_closed_first_sends_nothing() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    assert_eq!(fx.send("/feedback"), FeedbackSend::Started);
    fx.server.disconnect_sockets();
    fx.pool.run_until_stalled();
    let notices = fx.feedback_notices();
    assert_eq!(
        notices[0].description.as_deref(),
        Some("Connection or selection changed. Review and try again.")
    );
    assert!(fx.server.calls(UPLOAD).is_empty());
}

#[test]
fn a_failed_copy_says_so() {
    let mut fx = Fixture::new(OPERATE, "codex", true);
    fx.server.reply(UPLOAD, Ok(json!({"feedbackId": "fb"})));
    fx.send("/feedback");
    fx.pool.run_until_stalled();
    fx.server.script_clipboard_write(false);
    let id = fx.feedback_notices()[0].id.clone();
    let error = fx
        .pool
        .run_until(fx.banners().invoke(&id, COPY_ACTION))
        .unwrap_err();
    assert!(
        error.to_string().starts_with("Could not copy thread ID"),
        "{error}"
    );
    // The upload still has its notice.
    assert_eq!(fx.feedback_notices().len(), 1);
}
