//! Session-scoped usage reports presented by the usage route.
use super::*;
use crate::services::usage::{read_usage, refresh_usage, usage_summary_input};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    provider_usage_limits::{ProviderConsumeResetCreditInput, ProviderConsumeResetCreditResult},
    rpc::WsProviderConsumeResetCreditRpc,
    server::ServerConfig,
    usage::{UsageSummary, UsageSummaryInput},
};

#[derive(Clone, Debug, PartialEq)]
pub struct UsageTarget {
    pub id: EnvironmentId,
    pub label: String,
    pub generation: Generation,
    pub connected: bool,
    pub diagnostics: bool,
    pub settings_write: bool,
    pub providers_manage: bool,
    pub config: Option<Rc<ServerConfig>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResetCreditTarget {
    pub environment_id: EnvironmentId,
    pub input: ProviderConsumeResetCreditInput,
}

type ResetCreditFlightKey = (EnvironmentId, String);
type ResetCreditWaiter =
    futures::channel::oneshot::Sender<Result<ProviderConsumeResetCreditResult, ClientError>>;

#[derive(Default)]
pub(super) struct ResetCreditState {
    in_flight: RefCell<BTreeMap<ResetCreditFlightKey, Vec<ResetCreditWaiter>>>,
    listeners: RefCell<Vec<mpsc::UnboundedSender<()>>>,
}

impl ResetCreditState {
    fn notify(&self) {
        self.listeners
            .borrow_mut()
            .retain(|tx| tx.unbounded_send(()).is_ok());
    }
}

fn reset_credit_flight_key(target: &ResetCreditTarget) -> ResetCreditFlightKey {
    let detail = match &target.input {
        t3_contracts::provider_usage_limits::ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(instance) => {
            format!(
                "instance:{}:{}",
                instance.instance_id.0,
                instance
                    .credit_id
                    .as_ref()
                    .and_then(Option::as_ref)
                    .map_or("", |s| s.0.as_str())
            )
        }
        t3_contracts::provider_usage_limits::ProviderConsumeResetCreditInput::UsageLimitSourceConsumeResetCreditInput(source) => {
            format!(
                "source:{}:{}:{}",
                source.source_id.0, source.account_id.0, source.credit_id.0
            )
        }
    };
    (target.environment_id.clone(), detail)
}

fn clone_reset_credit_error(error: &ClientError) -> ClientError {
    match error {
        ClientError::Disconnected => ClientError::Disconnected,
        ClientError::DeliveryUnknown => ClientError::DeliveryUnknown,
        ClientError::PermissionDenied { method } => ClientError::PermissionDenied {
            method: method.clone(),
        },
        ClientError::ServerPermissionDenied(message) => {
            ClientError::ServerPermissionDenied(message.clone())
        }
        ClientError::EnvironmentMismatch => ClientError::EnvironmentMismatch,
        ClientError::InvalidPayload(message) => ClientError::InvalidPayload(message.clone()),
        ClientError::ScriptMismatch(message) => ClientError::ScriptMismatch(message.clone()),
        ClientError::Cancelled => ClientError::Cancelled,
        ClientError::SessionChanged => ClientError::SessionChanged,
        ClientError::Unsupported(op) => ClientError::Unsupported(op),
        ClientError::Rejected { message, detail } => ClientError::Rejected {
            message: message.clone(),
            detail: detail.clone(),
        },
        ClientError::Platform(_) | ClientError::Codec(_) => ClientError::DeliveryUnknown,
    }
}

fn reset_credit_command_error(error: crate::rpc::RpcCallError) -> ClientError {
    match error {
        crate::rpc::RpcCallError::NotSent(ClientError::Disconnected) => ClientError::SessionChanged,
        crate::rpc::RpcCallError::NotSent(error) => error,
        crate::rpc::RpcCallError::Rejected(errors) => {
            match crate::rpc::RpcCallError::Rejected(errors).into_client_error() {
                ClientError::Rejected {
                    detail: Some(detail),
                    ..
                } => ClientError::Rejected {
                    message: detail,
                    detail: None,
                },
                other => other,
            }
        }
        // Any failure after send may have redeemed the credit; never retry automatically.
        crate::rpc::RpcCallError::Unknown
        | crate::rpc::RpcCallError::Defect
        | crate::rpc::RpcCallError::Interrupted
        | crate::rpc::RpcCallError::InvalidResponse
        | crate::rpc::RpcCallError::Overflow => ClientError::DeliveryUnknown,
    }
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn usage_targets(&self) -> Vec<UsageTarget> {
        let snapshot = self.store().snapshot();
        self.environments()
            .into_iter()
            .map(|env| {
                let session = self.client(&env.id).and_then(|c| c.session());
                let grants =
                    |scope| session.as_ref().and_then(|s| s.grants_scope(scope)) == Some(true);
                let config = snapshot
                    .environments
                    .get(&env.id)
                    .and_then(|s| s.config.clone());
                UsageTarget {
                    id: env.id,
                    label: env.label,
                    generation: env.state.generation,
                    connected: session.is_some() && env.state.phase == Phase::Connected,
                    diagnostics: grants(AuthEnvironmentScope::DiagnosticsRead),
                    settings_write: grants(AuthEnvironmentScope::SettingsWrite),
                    providers_manage: grants(AuthEnvironmentScope::ProvidersManage),
                    config,
                }
            })
            .collect()
    }
    /// Binds a reset-credit redemption to the current live session and target before confirmation.
    pub fn bind_reset_credit(
        &self,
        environment_id: &EnvironmentId,
        input: ProviderConsumeResetCreditInput,
    ) -> Result<crate::services::sessions::SessionBoundAction<ResetCreditTarget>, ClientError> {
        let target = ResetCreditTarget {
            environment_id: environment_id.clone(),
            input,
        };
        let binding = self.bind_action(environment_id, target.clone())?;
        let endpoint = binding.endpoint(self, Some(&target))?;
        if !endpoint.available::<WsProviderConsumeResetCreditRpc>(&target.input) {
            return Err(ClientError::PermissionDenied {
                method: <WsProviderConsumeResetCreditRpc as crate::rpc::RpcMethod>::NAME.into(),
            });
        }
        Ok(binding)
    }
    /// Returns true when the binding still matches the live session and target.
    pub fn reset_credit_binding_current(
        &self,
        binding: &crate::services::sessions::SessionBoundAction<ResetCreditTarget>,
        current: &ResetCreditTarget,
    ) -> bool {
        binding.is_current(self, current)
    }
    /// Returns true while any reset-credit redemption is in flight on this client runtime.
    pub fn is_reset_credit_busy(&self) -> bool {
        !self.inner.reset_credits.in_flight.borrow().is_empty()
    }
    /// Emits whenever the set of in-flight reset-credit redemptions changes.
    pub fn reset_credit_changes(&self) -> LocalBoxStream<'static, ()> {
        let (tx, rx) = mpsc::unbounded();
        let mut listeners = self.inner.reset_credits.listeners.borrow_mut();
        listeners.retain(|listener| !listener.is_closed());
        listeners.push(tx);
        rx.boxed_local()
    }
    /// Redeems a reset credit on the bound session without automatic retries.
    ///
    /// Runs inside a runtime-owned task (with single-flight coalescing per target) so unmounting
    /// the Usage or Composer screen never cancels the underlying RPC.
    pub fn consume_reset_credit(
        &self,
        binding: &crate::services::sessions::SessionBoundAction<ResetCreditTarget>,
        current: &ResetCreditTarget,
    ) -> LocalBoxFuture<'static, Result<ProviderConsumeResetCreditResult, ClientError>> {
        let endpoint = match binding.endpoint(self, Some(current)) {
            Ok(endpoint) => endpoint,
            Err(error) => return futures::future::ready(Err(error)).boxed_local(),
        };
        let key = reset_credit_flight_key(current);
        let (tx, rx) = futures::channel::oneshot::channel();
        let should_spawn = {
            let mut in_flight = self.inner.reset_credits.in_flight.borrow_mut();
            if let Some(waiters) = in_flight.get_mut(&key) {
                waiters.push(tx);
                false
            } else {
                in_flight.insert(key.clone(), vec![tx]);
                true
            }
        };
        if should_spawn {
            self.inner.reset_credits.notify();
            let state = self.inner.reset_credits.clone();
            let input = current.input.clone();
            (self.inner.spawn)(
                async move {
                    let result = endpoint
                        .command::<WsProviderConsumeResetCreditRpc>(input)
                        .await
                        .map_err(reset_credit_command_error);
                    let waiters = state.in_flight.borrow_mut().remove(&key);
                    state.notify();
                    if let Some(mut waiters) = waiters
                        && let Some(last) = waiters.pop()
                    {
                        for waiter in waiters {
                            let cloned = match &result {
                                Ok(ok) => Ok(ok.clone()),
                                Err(err) => Err(clone_reset_credit_error(err)),
                            };
                            let _ = waiter.send(cloned);
                        }
                        let _ = last.send(result);
                    }
                }
                .boxed_local(),
            );
        }
        async move { rx.await.unwrap_or(Err(ClientError::DeliveryUnknown)) }.boxed_local()
    }
    pub fn refresh_usage_limits(
        &self,
        coordinator: &crate::services::usage::UsageLimitsRefresh,
        environment: EnvironmentId,
        automatic: bool,
    ) -> crate::services::usage::LimitsRefreshResult {
        let providers = self.first_run();
        let id = environment.clone();
        coordinator.refresh(
            environment,
            Rc::new(self.inner.platform.clone()),
            automatic,
            async move {
                providers.refresh_providers(&id, None).await?;
                Ok(serde_json::Value::Null)
            },
        )
    }
    pub fn usage_clock_ms(&self) -> u64 {
        self.inner.platform.now_epoch_ms()
    }
    /// Dropping the report stream (period, destination or session change) drops the in-flight read.
    pub fn usage_report(
        &self,
        id: &EnvironmentId,
        input: UsageSummaryInput,
        refresh: bool,
    ) -> LocalBoxStream<'static, crate::types::QueryState<Rc<UsageSummary>>> {
        let Some(endpoint) = self
            .client(id)
            .and_then(|c| c.session())
            .filter(|s| s.grants_scope(AuthEnvironmentScope::DiagnosticsRead) == Some(true))
        else {
            return futures::stream::empty().boxed_local();
        };
        let input = if input.model_filter.is_some() {
            input
        } else {
            let filter = self
                .store()
                .snapshot()
                .environments
                .get(id)
                .and_then(|env| env.config.as_ref())
                .and_then(|config| config.settings.usage_model_filter.clone());
            usage_summary_input(input, filter)
        };
        let platform = self.inner.platform.clone();
        let resource = Resource::new(ResourcePolicy::default(), Generation(0));
        let changes = resource.observe(platform.now_epoch_ms());
        let snapshots = resource.clone();
        let updates = changes.map(move |_| snapshots.snapshot());
        let drive = async move {
            if refresh {
                let _ = refresh_usage(&resource, &endpoint, &platform, input).await;
            } else {
                let _ = read_usage(&resource, &endpoint, &platform, input).await;
            }
            resource.close();
        };
        futures::stream::select(
            updates,
            futures::stream::once(drive).filter_map(|()| futures::future::ready(None)),
        )
        .boxed_local()
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePreferences {
    pub metric: UsageMetric,
    pub window_days: u32,
    #[serde(default)]
    pub hidden_providers: Vec<t3_contracts::usage::UsageProviderKind>,
}
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageMetric {
    Limits,
    Cost,
    Tokens,
}
impl Default for UsagePreferences {
    fn default() -> Self {
        Self {
            metric: UsageMetric::Limits,
            window_days: 30,
            hidden_providers: Vec::new(),
        }
    }
}
fn preference_key() -> crate::platform::StorageKey {
    crate::platform::StorageKey::new(
        crate::view_logic::shell::ui_state::PREFERENCES_NAMESPACE,
        None,
        "t3code:usage-page-preferences:v1",
    )
}
impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub async fn usage_preferences(&self) -> UsagePreferences {
        self.inner
            .platform
            .get(crate::platform::StorageArea::Ordinary, preference_key())
            .await
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_slice::<UsagePreferences>(&b).ok())
            .filter(|p| matches!(p.window_days, 1 | 7 | 30 | 90))
            .unwrap_or_default()
    }
    pub async fn save_usage_preferences(
        &self,
        prefs: &UsagePreferences,
    ) -> Result<(), ClientError> {
        use crate::platform::{StorageArea, StorageWrite};
        self.inner
            .platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: preference_key(),
                    value: Some(serde_json::to_vec(prefs)?),
                }],
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CallKind, environment::FakeEnvironment};
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    #[test]
    fn usage_report_applies_the_destination_filter_to_every_hourly_request() {
        let mut pool = LocalPool::new();
        let worker = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| worker.spawn_local(task).expect("usage task"));
        let server = FakeEnvironment::new("machine", spawn.clone());
        server.set_permissions(&["diagnostics:read", "orchestration:read"]);
        let filter = json!({"exclude":[{"model":"private-model"}]});
        server.edit_config(|config| config["settings"]["usageModelFilter"] = filter.clone());
        server.register("server.getUsageSummary", CallKind::Unary);
        let summary = json!({
            "contractVersion":6,"readAt":"2026-08-11T12:38:00Z","timeZone":"UTC",
            "sinceDay":"2026-08-10","untilDay":"2026-08-11","buckets":[],
            "pricing":{"status":"fresh","source":"test","knownModels":0,"fetchedAt":null},
            "scanDurationMs":1,
            "sources":[{"fingerprint":{"hostId":"host","provider":"codex","resolvedHomePath":"/src","volumeId":"disk"},
                "status":"ok","scannedFiles":1,"skippedFiles":0,"malformedRecords":0,
                "distinctSessions":0,"message":null,"refreshing":true}]
        });
        server.reply("server.getUsageSummary", Ok(summary.clone()));
        server.reply("server.getUsageSummary", Ok(summary.clone()));
        let mut settled = summary;
        settled["sources"][0]
            .as_object_mut()
            .expect("source")
            .remove("refreshing");
        server.reply("server.getUsageSummary", Ok(settled));
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing()))
            .expect("pair");
        pool.run_until_stalled();
        let mut window = json!({
            "sinceDay":"2026-08-10","untilDay":"2026-08-11","timeZone":"UTC","resolution":"hour",
            "sinceTime":"2026-08-10T12:37:00.000Z","untilTime":"2026-08-11T12:37:00.000Z"
        });
        let input = serde_json::from_value(window.clone()).expect("hourly window");
        let targets = runtime.usage_targets();
        let states = pool.run_until(
            runtime
                .usage_report(&targets[0].id, input, false)
                .collect::<Vec<_>>(),
        );
        assert!(
            states
                .iter()
                .any(|state| state.loading && state.value.is_some())
        );
        assert!(
            states
                .last()
                .is_some_and(|state| !state.loading && state.value.is_some())
        );
        window["modelFilter"] = filter;
        let mut provisional = window.clone();
        provisional["provisional"] = json!(true);
        let mut awaited = window.clone();
        awaited["awaitRefresh"] = json!(true);
        assert_eq!(
            server.calls("server.getUsageSummary"),
            [provisional, window, awaited]
        );
    }

    #[test]
    fn reset_credit_requires_providers_manage_is_session_bound_and_never_auto_retries() {
        let mut pool = LocalPool::new();
        let worker = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| worker.spawn_local(task).expect("reset task"));
        let server = FakeEnvironment::new("machine", spawn.clone());
        server.register("provider.consumeResetCredit", CallKind::Unary);
        server.set_permissions(&["orchestration:read", "diagnostics:read"]);

        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing()))
            .expect("pair");
        pool.run_until_stalled();
        let env_id = runtime.usage_targets()[0].id.clone();
        assert!(!runtime.usage_targets()[0].providers_manage);

        let input: ProviderConsumeResetCreditInput =
            serde_json::from_value(json!({"instanceId": "claude-a", "creditId": "grant-a"}))
                .expect("valid input");
        let target = ResetCreditTarget {
            environment_id: env_id.clone(),
            input: input.clone(),
        };

        // Without providers:manage, binding is refused client-side with zero RPC calls.
        let denied = runtime.bind_reset_credit(&env_id, input.clone());
        assert!(matches!(denied, Err(ClientError::PermissionDenied { .. })));
        assert!(server.calls("provider.consumeResetCredit").is_empty());

        // Grant providers:manage and reconnect so session carries the scope.
        server.set_permissions(&["orchestration:read", "providers:manage"]);
        pool.run_until(runtime.reconnect(&env_id))
            .expect("reconnect");
        pool.run_until_stalled();
        assert!(runtime.usage_targets()[0].providers_manage);

        // Bind, then check target-change refusal (different instance or different environment).
        let binding = runtime
            .bind_reset_credit(&env_id, input.clone())
            .expect("bind");
        let other_instance = ResetCreditTarget {
            environment_id: env_id.clone(),
            input: serde_json::from_value(json!({"instanceId": "claude-b", "creditId": "grant-b"}))
                .unwrap(),
        };
        let err = pool
            .run_until(runtime.consume_reset_credit(&binding, &other_instance))
            .unwrap_err();
        assert!(matches!(err, ClientError::SessionChanged));
        assert_eq!(
            err.to_string(),
            "Connection or selection changed. Review and try again."
        );
        let other_env = ResetCreditTarget {
            environment_id: EnvironmentId("other-env".into()),
            input: input.clone(),
        };
        let err = pool
            .run_until(runtime.consume_reset_credit(&binding, &other_env))
            .unwrap_err();
        assert!(matches!(err, ClientError::SessionChanged));
        assert!(server.calls("provider.consumeResetCredit").is_empty());

        // Session replacement while bound refuses with SessionChanged and zero RPC calls.
        pool.run_until(runtime.reconnect(&env_id))
            .expect("reconnect");
        pool.run_until_stalled();
        let err = pool
            .run_until(runtime.consume_reset_credit(&binding, &target))
            .unwrap_err();
        assert!(matches!(err, ClientError::SessionChanged));
        assert!(server.calls("provider.consumeResetCredit").is_empty());

        // Session invalidated after endpoint resolution (RpcCallError::NotSent) -> SessionChanged.
        let binding = runtime
            .bind_reset_credit(&env_id, input.clone())
            .expect("bind before invalidate");
        let pending_not_sent = runtime.consume_reset_credit(&binding, &target);
        runtime
            .client(&env_id)
            .expect("client")
            .session()
            .expect("session")
            .invalidate();
        let err = pool.run_until(pending_not_sent).unwrap_err();
        assert!(matches!(err, ClientError::SessionChanged));
        assert!(server.calls("provider.consumeResetCredit").is_empty());
        pool.run_until(runtime.reconnect(&env_id))
            .expect("reconnect after invalidate");
        pool.run_until_stalled();

        // Typed rejection preserves safe server detail.
        let binding = runtime
            .bind_reset_credit(&env_id, input.clone())
            .expect("bind");
        server.reply(
            "provider.consumeResetCredit",
            Err(json!({
                "_tag": "ProviderSetupError",
                "instanceId": "claude-a",
                "operation": "consume-reset-credit",
                "detail": "This provider does not bank reset credits."
            })),
        );
        let err = pool
            .run_until(runtime.consume_reset_credit(&binding, &target))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This provider does not bank reset credits."
        );
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 1);

        // Lost reply after send -> DeliveryUnknown, and NEVER retried after reconnect!
        let binding = runtime
            .bind_reset_credit(&env_id, input.clone())
            .expect("bind");
        let _deferred = server.defer_reply("provider.consumeResetCredit");
        let mut inflight = runtime.consume_reset_credit(&binding, &target);
        assert!(inflight.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 1 + 1);
        server.disconnect_sockets();
        let err = pool.run_until(inflight.as_mut()).unwrap_err();
        assert!(matches!(err, ClientError::DeliveryUnknown));
        assert_eq!(
            err.to_string(),
            "Connection lost. The change may not have applied."
        );
        // Even after reconnecting, no automatic retry is ever sent!
        pool.run_until(runtime.reconnect(&env_id))
            .expect("reconnect after drop");
        pool.run_until_stalled();
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 2);

        // Successful redemption returns the typed outcome.
        let binding = runtime
            .bind_reset_credit(&env_id, input)
            .expect("bind after reconnect");
        server.reply(
            "provider.consumeResetCredit",
            Ok(json!({"outcome": "reset"})),
        );
        let result = pool
            .run_until(runtime.consume_reset_credit(&binding, &target))
            .expect("redeem");
        assert_eq!(
            result.outcome,
            t3_contracts::provider_usage_limits::ProviderConsumeResetCreditOutcome::Reset
        );
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 3);

        // Finding 9a: NotSent(PermissionDenied) preserves PermissionDenied instead of SessionChanged.
        assert!(matches!(
            reset_credit_command_error(crate::rpc::RpcCallError::NotSent(
                ClientError::PermissionDenied {
                    method: "provider.consumeResetCredit".into(),
                }
            )),
            ClientError::PermissionDenied { .. }
        ));
        assert!(matches!(
            reset_credit_command_error(crate::rpc::RpcCallError::NotSent(
                ClientError::Disconnected
            )),
            ClientError::SessionChanged
        ));

        // Finding 2: dropping the caller's future (e.g. closing Usage/Composer screen) does NOT
        // cancel the runtime-owned RPC, and a second call for the same target coalesces via
        // single-flight while is_reset_credit_busy() stays true until completion.
        let binding = runtime
            .bind_reset_credit(&env_id, target.input.clone())
            .expect("bind detached");
        let deferred = server.defer_reply("provider.consumeResetCredit");
        let first_future = runtime.consume_reset_credit(&binding, &target);
        assert!(runtime.is_reset_credit_busy());
        pool.run_until_stalled();
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 4);

        // Drop the first caller's future mid-flight (simulates unmounting the screen).
        drop(first_future);
        pool.run_until_stalled();
        assert!(
            runtime.is_reset_credit_busy(),
            "runtime-owned redemption must survive caller drop"
        );

        // Second call for the same target coalesces onto the still-running RPC (no second RPC).
        let second_future = runtime.consume_reset_credit(&binding, &target);
        pool.run_until_stalled();
        assert_eq!(server.calls("provider.consumeResetCredit").len(), 4);

        // Complete the deferred server reply; waiter gets Reset and busy clears.
        deferred
            .send(Ok(json!({"outcome": "reset"})))
            .expect("send deferred reply");
        let coalesced = pool.run_until(second_future).expect("coalesced outcome");
        assert_eq!(
            coalesced.outcome,
            t3_contracts::provider_usage_limits::ProviderConsumeResetCreditOutcome::Reset
        );
        assert!(!runtime.is_reset_credit_busy());
    }

    #[test]
    fn in_flight_reset_credit_session_transitions_report_delivery_unknown_and_prune_listeners() {
        use futures::{executor::LocalPool, task::LocalSpawnExt};
        use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
        use t3_rpc::CallKind;

        type Transition = Box<
            dyn FnOnce(
                &mut LocalPool,
                &FakeEnvironment,
                &ClientRuntime<crate::testing::environment::EnvironmentPlatform>,
                &EnvironmentId,
            ),
        >;
        let scenarios: Vec<(&str, Transition)> = vec![
            (
                "disconnect",
                Box::new(|_, server, _, _| server.disconnect_sockets()),
            ),
            (
                "invalidate",
                Box::new(|_, _, runtime, env| {
                    runtime.client(env).unwrap().session().unwrap().invalidate()
                }),
            ),
            (
                "reconnect",
                Box::new(|pool, _, runtime, env| {
                    let _ = pool.run_until(runtime.reconnect(env));
                }),
            ),
            (
                "remove",
                Box::new(|pool, _, runtime, env| {
                    pool.run_until(runtime.remove(env)).expect("remove");
                }),
            ),
            (
                "downgrade",
                Box::new(|pool, server, runtime, env| {
                    server.set_permissions(&["orchestration:read"]);
                    let _ = pool.run_until(runtime.reconnect(env));
                }),
            ),
        ];

        for (name, act) in scenarios {
            let mut pool = LocalPool::new();
            let worker = pool.spawner();
            let spawn: Spawner = Rc::new(move |task| worker.spawn_local(task).expect("task"));
            let server = FakeEnvironment::new("machine", spawn.clone());
            server.register("provider.consumeResetCredit", CallKind::Unary);
            server.set_permissions(&["orchestration:read", "providers:manage"]);
            let runtime = ClientRuntime::new(
                server.platform(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn,
            );
            pool.run_until(runtime.pair(server.pairing()))
                .expect("pair");
            pool.run_until_stalled();
            let env_id = runtime.usage_targets()[0].id.clone();
            let input: ProviderConsumeResetCreditInput =
                serde_json::from_value(json!({"instanceId": "claude-a", "creditId": "grant-a"}))
                    .unwrap();
            let target = ResetCreditTarget {
                environment_id: env_id.clone(),
                input: input.clone(),
            };
            let binding = runtime
                .bind_reset_credit(&target.environment_id, target.input.clone())
                .unwrap();
            let _held = server.defer_reply("provider.consumeResetCredit");
            let mut flight = runtime.consume_reset_credit(&binding, &target);
            pool.run_until_stalled();
            assert_eq!(server.calls("provider.consumeResetCredit").len(), 1);

            act(&mut pool, &server, &runtime, &target.environment_id);
            pool.run_until_stalled();
            let result = (&mut flight)
                .now_or_never()
                .unwrap_or_else(|| panic!("{name}: in-flight redemption must settle"));
            assert!(
                matches!(result, Err(ClientError::DeliveryUnknown)),
                "{name}: expected DeliveryUnknown, got {result:?}"
            );
            assert!(
                !runtime.is_reset_credit_busy(),
                "{name}: busy must clear after DeliveryUnknown"
            );
            assert_eq!(
                server.calls("provider.consumeResetCredit").len(),
                1,
                "{name}: must never send more than 1 RPC"
            );

            // A later reconnect must never automatically re-send.
            let _ = pool.run_until(runtime.reconnect(&target.environment_id));
            pool.run_until_stalled();
            assert!(!runtime.is_reset_credit_busy());
            assert_eq!(server.calls("provider.consumeResetCredit").len(), 1);
        }

        // Mounting and unmounting screens repeatedly must prune closed change listeners.
        let pool = LocalPool::new();
        let worker = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| worker.spawn_local(task).expect("task"));
        let server = FakeEnvironment::new("prune", spawn.clone());
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        for _ in 0..10 {
            let sub = runtime.reset_credit_changes();
            drop(sub);
        }
        let live = runtime.reset_credit_changes();
        assert_eq!(
            runtime.inner.reset_credits.listeners.borrow().len(),
            1,
            "dropped reset_credit_changes listeners must be pruned on subscribe"
        );
        drop(live);
    }
}
