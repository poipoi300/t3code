//! App-wide observation of the live RPC sessions. Wire request IDs restart on every socket.

use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use futures::{StreamExt, channel::mpsc, future, stream::LocalBoxStream};
use t3_contracts::rpc::{
    RpcMethod, WsOrchestrationV2DispatchCommandRpc, WsOrchestrationV2LaunchThreadRpc,
};
use t3_rpc::Request;

use crate::{
    platform::Platform,
    types::EnvironmentId,
    view_logic::shell::request_latency::{
        MAX_TRACKED_RPC_ACK_REQUESTS, RequestLatency, SlowRequest,
    },
};

#[derive(Clone, Default)]
pub(crate) struct RpcActivity(Rc<RefCell<State>>);

type FanoutLookup = Box<dyn Fn(&EnvironmentId, &str, &str) -> Option<String>>;

#[derive(Default)]
struct State {
    latency: RequestLatency,
    next: u64,
    latency_changes: Vec<mpsc::Sender<()>>,
    prompt_sends: Vec<mpsc::UnboundedSender<EnvironmentId>>,
    recent_prompts: VecDeque<Prompt>,
    fanout_group: Option<FanoutLookup>,
}

struct Prompt {
    environment: EnvironmentId,
    command: String,
    fanout_group: Option<String>,
}

impl State {
    fn wake_latency(&mut self) {
        self.latency_changes
            .retain_mut(|sender| match sender.try_send(()) {
                Ok(()) => true,
                Err(error) => error.is_full(),
            });
    }
}

impl RpcActivity {
    pub(crate) fn bind_fanout_groups(
        &self,
        lookup: impl Fn(&EnvironmentId, &str, &str) -> Option<String> + 'static,
    ) {
        self.0.borrow_mut().fanout_group = Some(Box::new(lookup));
    }

    pub(crate) fn slow_requests(
        &self,
        platform: impl Platform + 'static,
    ) -> LocalBoxStream<'static, Vec<SlowRequest>> {
        let (sender, changes) = mpsc::channel(0);
        self.0.borrow_mut().latency_changes.push(sender);
        futures::stream::unfold(
            (self.clone(), platform, changes, None),
            |(activity, platform, mut changes, mut previous)| async move {
                loop {
                    let delay = {
                        let now = platform.monotonic_ms();
                        let mut state = activity.0.borrow_mut();
                        state.latency.tick(now);
                        let slow = state.latency.slow();
                        if previous.as_deref() != Some(slow) {
                            let snapshot = slow.to_vec();
                            previous = Some(snapshot.clone());
                            drop(state);
                            return Some((snapshot, (activity, platform, changes, previous)));
                        }
                        state
                            .latency
                            .next_deadline()
                            .map(|deadline| deadline.saturating_sub(now))
                    };
                    if let Some(delay) = delay {
                        let _ = future::select(changes.next(), platform.sleep(delay)).await;
                    } else {
                        changes.next().await?;
                    }
                }
            },
        )
        .boxed_local()
    }

    pub(crate) fn prompt_sends(&self) -> LocalBoxStream<'static, EnvironmentId> {
        let (sender, receiver) = mpsc::unbounded();
        self.0.borrow_mut().prompt_sends.push(sender);
        receiver.boxed_local()
    }
}

pub(super) struct ActivitySession {
    pub activity: RpcActivity,
    pub platform: Rc<dyn Platform>,
    pub environment: EnvironmentId,
    pub label: String,
}

impl ActivitySession {
    pub fn observe(&self, request: &Request) -> Option<Observation> {
        if !RequestLatency::tracks(&request.tag) {
            return None;
        }
        let mut state = self.activity.0.borrow_mut();
        state.next += 1;
        let id = state.next.to_string();
        state.latency.sent_at(
            &id,
            &request.tag,
            &format!("{} · {}", request.tag, self.label),
            self.platform.now_epoch_ms(),
            self.platform.monotonic_ms(),
        );
        state.wake_latency();
        let prompt = prompt_command(request).map(|command| {
            let fanout_group = if request.tag == WsOrchestrationV2LaunchThreadRpc::TAG {
                request.payload["threadId"].as_str().and_then(|thread| {
                    state.fanout_group.as_ref()?(&self.environment, thread, command)
                })
            } else {
                None
            };
            Prompt {
                environment: self.environment.clone(),
                command: command.to_owned(),
                fanout_group,
            }
        });
        Some(Observation {
            activity: self.activity.clone(),
            id,
            prompt,
        })
    }
}

fn prompt_command(request: &Request) -> Option<&str> {
    let input = &request.payload;
    if !matches!(input["creationSource"].as_str(), Some("web" | "mobile")) {
        return None;
    }
    let is_prompt = match request.tag.as_str() {
        WsOrchestrationV2DispatchCommandRpc::TAG => {
            input["type"] == "message.dispatch"
                && input["createdBy"] == "user"
                && input["idleCompaction"].is_null()
                && input["guestMessageId"].is_null()
                && input["manualContinuationOfRunId"].is_null()
        }
        WsOrchestrationV2LaunchThreadRpc::TAG => input["initialMessage"].is_object(),
        _ => false,
    };
    if !is_prompt {
        return None;
    }
    input["commandId"].as_str()
}

pub(super) struct Observation {
    activity: RpcActivity,
    id: String,
    prompt: Option<Prompt>,
}

impl Observation {
    pub fn accepted(mut self) {
        if let Some(prompt) = self.prompt.take() {
            let mut state = self.activity.0.borrow_mut();
            let mut recent = state
                .recent_prompts
                .iter()
                .filter(|previous| previous.environment == prompt.environment);
            if recent
                .clone()
                .any(|previous| previous.command == prompt.command)
            {
                return;
            }
            let same_submission = prompt.fanout_group.as_ref().is_some_and(|group| {
                recent.any(|previous| previous.fanout_group.as_ref() == Some(group))
            });
            if !same_submission {
                state
                    .prompt_sends
                    .retain(|sender| sender.unbounded_send(prompt.environment.clone()).is_ok());
            }
            if state.recent_prompts.len() == MAX_TRACKED_RPC_ACK_REQUESTS {
                state.recent_prompts.pop_front();
            }
            state.recent_prompts.push_back(prompt);
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let mut state = self.activity.0.borrow_mut();
        state.latency.acknowledged(&self.id);
        // A completion may have removed the next deadline, even if the call was never slow.
        state.wake_latency();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakePlatform;
    use futures::FutureExt;
    use serde_json::json;

    fn dispatch(command: &str) -> Request {
        Request {
            id: 0.into(),
            tag: WsOrchestrationV2DispatchCommandRpc::TAG.into(),
            payload: json!({
                "type": "message.dispatch",
                "commandId": command,
                "creationSource": "web",
                "createdBy": "user",
            }),
            trace_id: None,
            span_id: None,
            sampled: None,
            headers: Vec::new(),
            is_notification: None,
            discard: None,
        }
    }

    #[test]
    fn only_accepted_interactive_prompts_emit_once_per_environment_and_command() {
        let activity = RpcActivity::default();
        let platform = Rc::new(FakePlatform::default());
        let first = ActivitySession {
            activity: activity.clone(),
            platform: platform.clone(),
            environment: "first".into(),
            label: "First".into(),
        };
        let second = ActivitySession {
            activity: activity.clone(),
            platform,
            environment: "second".into(),
            label: "Second".into(),
        };
        let mut sends = activity.prompt_sends();

        drop(first.observe(&dispatch("interrupted")));
        let mut compact = dispatch("compact");
        compact.payload["idleCompaction"] = json!("onReturn");
        first.observe(&compact).expect("observed RPC").accepted();
        let mut agent = dispatch("agent");
        agent.payload["createdBy"] = json!("agent");
        first.observe(&agent).expect("observed RPC").accepted();
        let mut guest = dispatch("guest");
        guest.payload["guestMessageId"] = json!("guest-message");
        first.observe(&guest).expect("observed RPC").accepted();
        let mut resume = dispatch("resume");
        resume.payload["manualContinuationOfRunId"] = json!("interrupted-run");
        first.observe(&resume).expect("observed RPC").accepted();
        assert!(sends.next().now_or_never().is_none());

        for session in [&first, &first, &second] {
            session
                .observe(&dispatch("shared-id"))
                .expect("observed RPC")
                .accepted();
        }
        assert_eq!(sends.next().now_or_never(), Some(Some("first".into())));
        assert_eq!(sends.next().now_or_never(), Some(Some("second".into())));
        assert!(sends.next().now_or_never().is_none());
    }
}
