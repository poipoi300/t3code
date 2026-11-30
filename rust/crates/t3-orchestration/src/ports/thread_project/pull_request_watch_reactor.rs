use super::pull_request_watch::{
    PULL_REQUEST_WATCH_NO_CHECKS_MS, PullRequestWatchChange, PullRequestWatchWake,
    combine_pull_request_watch_wakes, evaluate_pull_request_watch, pull_request_watch_message,
};
use crate::{
    api::*,
    error::{Error, PullRequestHostError, Result},
    projections::{store::ProjectionStore, write::PullRequestIdentityRegistry},
    runtime::threads::{ThreadServiceScope, date_ms, normalize_pull_request_key},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use t3_contracts::{pull_request::*, thread_pull_request::*};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const QUIET_REREAD_MS: i64 = 10 * 60_000;
const FINGERPRINT_REREAD_MS: i64 = 30 * 60_000;

pub struct PullRequestWatchServices {
    pub projections: Arc<ProjectionStore>,
    pub commands: Arc<dyn CommandDispatcher>,
    pub pull_requests: Arc<dyn PullRequestBackend>,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdGenerator>,
}

#[derive(Clone)]
struct Target {
    thread: OrchestrationV2AppThread,
    link: ThreadPullRequestLink,
    watch: ThreadPullRequestWatch,
}
struct Group {
    key: String,
    targets: Vec<Target>,
    fingerprint: String,
}
#[derive(Clone)]
struct LastRead {
    at: i64,
    fingerprint: String,
    in_flight: bool,
    remarks_complete: bool,
    watches: BTreeSet<String>,
    host: Option<PullRequestWatchFingerprint>,
}
#[derive(Clone)]
struct Tail {
    count: u64,
    comments: Vec<PullRequestComment>,
}
#[derive(Clone)]
struct ThreadTails {
    fetched_at: i64,
    visible_through: i64,
    tails: BTreeMap<String, Tail>,
}
struct WatchLife {
    thread_id: Value,
    pull_request: String,
    started_at: i64,
    head_sha: Option<String>,
    pushed_at: i64,
    longest_quiet_ms: i64,
    wakes: u64,
    reads: u64,
}
impl WatchLife {
    fn new(target: &Target) -> Self {
        let started_at = date_ms(&target.watch.started_at.0).unwrap_or_default();
        Self {
            thread_id: json!(target.thread.id),
            pull_request: key(&target.link),
            started_at,
            head_sha: target.watch.head_sha.as_ref().map(|sha| sha.0.clone()),
            pushed_at: started_at,
            longest_quiet_ms: 0,
            wakes: 0,
            reads: 0,
        }
    }
    fn read(&mut self, head: Option<&str>, now: i64) {
        let head = head.map(str::to_owned).or_else(|| self.head_sha.clone());
        if self.head_sha.is_some() && self.head_sha != head {
            self.longest_quiet_ms = self.longest_quiet_ms.max(now - self.pushed_at);
            self.pushed_at = now;
        }
        self.head_sha = head;
        self.reads += 1;
    }
    /// [`Self::ended`] as a log value: ids, a pull request reference and counters (the TypeScript
    /// reactor logs the same fields).
    fn ended_loggable(
        &self,
        reason: &'static str,
        now: i64,
        booted: i64,
    ) -> t3_contracts::log_safe::LogText {
        t3_contracts::log_safe::LogText::new(self.ended(reason, now, booted).to_string())
    }
    fn ended(&self, reason: &str, now: i64, booted: i64) -> Value {
        let minutes = |ms: i64| (ms.max(0) + 30_000) / 60_000;
        let quiet = now - self.pushed_at;
        json!({"threadId":self.thread_id,"pullRequest":self.pull_request,"reason":reason,"minutes":minutes(now-self.started_at),"quietMinutes":minutes(quiet),"longestQuietMinutes":minutes(self.longest_quiet_ms.max(quiet)),"wakes":self.wakes,"reads":self.reads,"partial":self.started_at<booted})
    }
}
fn life_key(target: &Target) -> String {
    format!(
        "{} {} {}",
        json!(target.thread.id),
        key(&target.link),
        target.watch.started_at.0
    )
}
#[derive(Default)]
struct Cache {
    reads: BTreeMap<String, LastRead>,
    tails: BTreeMap<String, ThreadTails>,
    failures: BTreeMap<String, u32>,
    groups: BTreeMap<String, PullRequestRef>,
    lives: BTreeMap<String, WatchLife>,
}
struct HeldWake {
    key: String,
    target: Target,
    next: Option<ThreadPullRequestWatch>,
    ended: Option<ThreadPullRequestWatch>,
    wake: PullRequestWatchWake,
    remarks: bool,
    reason: Option<&'static str>,
}

pub struct PullRequestWatchReactor {
    services: PullRequestWatchServices,
    cache: Mutex<Cache>,
    passes: Mutex<()>,
    scope: ThreadServiceScope,
    tasks: TaskTracker,
    started: AtomicBool,
    feeds: Mutex<BTreeMap<String, CancellationToken>>,
    identities: Option<Arc<dyn PullRequestIdentityRegistry>>,
    booted_at: i64,
}

fn key(link: &ThreadPullRequestLink) -> String {
    format!(
        "{}/{}#{}",
        link.host.0.trim().to_lowercase(),
        link.repository.0.trim().to_lowercase(),
        link.number
    )
}
fn watch_key(target: &Target) -> String {
    format!("{} {}", json!(target.thread.id), target.watch.started_at.0)
}
fn snapshot_fingerprint(link: &ThreadPullRequestLink) -> Result<String> {
    let Some(snapshot) = &link.snapshot else {
        return Ok(String::new());
    };
    let snapshot = serde_json::to_value(snapshot)?;
    Ok([
        "state",
        "updatedAt",
        "checksState",
        "mergeability",
        "reviewDecision",
        "isDraft",
    ]
    .iter()
    .map(|field| match &snapshot[*field] {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        value => value.to_string(),
    })
    .collect::<Vec<_>>()
    .join(" "))
}
fn reference(target: &Target) -> Result<PullRequestRef> {
    Ok(serde_json::from_value(
        json!({"projectId":target.thread.project_id,"host":target.link.host,"repository":target.link.repository,"number":target.link.number,"allowStale":false}),
    )?)
}
fn plan(
    group: &Group,
    last: Option<&LastRead>,
    host: Option<&PullRequestWatchFingerprint>,
    now: i64,
) -> (bool, bool) {
    let Some(last) = last.filter(|last| {
        group
            .targets
            .iter()
            .all(|target| last.watches.contains(&watch_key(target)))
    }) else {
        return (true, true);
    };
    let checks_due = group.targets.iter().any(|target| {
        target.watch.checks_pending.is_none()
            || target
                .watch
                .checks_awaited_since
                .as_ref()
                .and_then(Option::as_ref)
                .and_then(|date| date_ms(&date.0))
                .is_some_and(|since| now - since >= PULL_REQUEST_WATCH_NO_CHECKS_MS)
    });
    match host {
        None => {
            let read = last.in_flight
                || !last.remarks_complete
                || last.fingerprint != group.fingerprint
                || now - last.at >= QUIET_REREAD_MS;
            (read || checks_due, read)
        }
        Some(host) => {
            let activity = last
                .host
                .as_ref()
                .is_none_or(|previous| previous.remarks != host.remarks)
                || !last.remarks_complete
                || now - last.at >= FINGERPRINT_REREAD_MS;
            (
                activity
                    || checks_due
                    || last
                        .host
                        .as_ref()
                        .is_none_or(|previous| previous.status != host.status)
                    || last.in_flight,
                activity,
            )
        }
    }
}
fn watches_equal(left: &ThreadPullRequestWatch, right: &ThreadPullRequestWatch) -> Result<bool> {
    let normalize = |watch: &ThreadPullRequestWatch| -> Result<Value> {
        let mut value = serde_json::to_value(watch)?;
        for field in ["owedChecks", "awaitingApproval"] {
            if value[field].is_null() {
                value[field] = json!([]);
            }
        }
        if value["approvalAnnounced"].is_null() {
            value["approvalAnnounced"] = json!(false);
        }
        Ok(value)
    };
    Ok(normalize(left)? == normalize(right)?)
}

impl PullRequestWatchReactor {
    pub fn new(services: PullRequestWatchServices) -> Self {
        let booted_at = date_ms(&services.clock.now().0).unwrap_or_default();
        Self {
            services,
            booted_at,
            cache: Mutex::new(Cache::default()),
            passes: Mutex::new(()),
            scope: ThreadServiceScope::default(),
            tasks: TaskTracker::new(),
            started: AtomicBool::new(false),
            feeds: Mutex::new(BTreeMap::new()),
            identities: None,
        }
    }
    pub fn with_identity_registry(
        mut self,
        identities: Arc<dyn PullRequestIdentityRegistry>,
    ) -> Self {
        self.identities = Some(identities);
        self
    }
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        self.scope.run(async { self.start_inner() }).await
    }

    fn start_inner(self: &Arc<Self>) -> Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let reactor = self.clone();
        self.tasks.spawn(async move {
            let cancellation = reactor.scope.cancellation();
            let mut cadence = tokio::time::interval(Duration::from_secs(120));
            cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! { biased;
                    _ = cancellation.cancelled() => break,
                    _ = cadence.tick() => {
                        if let Err(error) = reactor.sweep().await
                            && !matches!(error, Error::Cancelled) {
                            t3_contracts::log::warn!(error = error.loggable(), "pull request watch sweep failed");
                        }
                        if let Err(error) = reactor.scope.run(reactor.follow_changes()).await
                            && !matches!(error, Error::Cancelled) {
                            t3_contracts::log::warn!(error = error.loggable(), "pull request watch feeds failed");
                        }
                    },
                }
            }
        });
        Ok(())
    }
    pub async fn sweep(self: &Arc<Self>) -> Result<()> {
        self.scope.run(self.pass(None)).await
    }
    pub async fn read_on_change(self: &Arc<Self>, identity: ThreadPullRequestKey) -> Result<()> {
        let identity = match &self.identities {
            Some(registry) => normalize_pull_request_key(registry.as_ref(), &identity, None)?,
            None => identity,
        };
        let identity = format!(
            "{}/{}#{}",
            identity.host.0.trim().to_lowercase(),
            identity.repository.0.trim().to_lowercase(),
            identity.number
        );
        self.scope.run(self.pass(Some(identity))).await
    }
    pub async fn shutdown(&self) {
        self.scope.shutdown().await;
        self.tasks.close();
        self.tasks.wait().await;
    }

    async fn follow_changes(self: &Arc<Self>) -> Result<()> {
        let wanted = self.cache.lock().await.groups.clone();
        let mut feeds = self.feeds.lock().await;
        feeds.retain(|key, cancellation| {
            if wanted.contains_key(key) && !cancellation.is_cancelled() {
                true
            } else {
                cancellation.cancel();
                false
            }
        });
        for (key, reference) in wanted {
            if feeds.contains_key(&key) {
                continue;
            }
            let mut changes = match self.services.pull_requests.changes(reference.clone()).await {
                Ok(changes) => changes,
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    t3_contracts::log::warn!(
                        error = error.loggable(),
                        "pull request watch feed unavailable"
                    );
                    continue;
                }
            };
            let cancellation = self.scope.cancellation();
            feeds.insert(key, cancellation.clone());
            let identity = ThreadPullRequestKey {
                host: reference
                    .host
                    .clone()
                    .flatten()
                    .ok_or_else(|| Error::Decode {
                        entity: "watch feed reference",
                        detail: "missing host".into(),
                    })?,
                repository: reference.repository.clone(),
                number: reference.number,
            };
            let reactor = self.clone();
            self.tasks.spawn(async move {
                loop {
                    tokio::select! { biased;
                        _ = cancellation.cancelled() => break,
                        changed = changes.changed() => {
                            if changed.is_err() { break; }
                            changes.borrow_and_update();
                            let result = tokio::select! { biased;
                                _ = cancellation.cancelled() => break,
                                result = reactor.read_on_change(identity.clone()) => result,
                            };
                            if let Err(error) = result {
                                if matches!(error, Error::Cancelled) { break; }
                                t3_contracts::log::warn!(error = error.loggable(), "pull request watch change read failed");
                            }
                        }
                    }
                }
                cancellation.cancel();
            });
        }
        Ok(())
    }

    async fn pass(self: &Arc<Self>, changed: Option<String>) -> Result<()> {
        // A pass snapshots and advances watches; a second pass must not reuse that snapshot.
        let _pass = self.passes.lock().await;
        let cancellation = self.scope.cancellation();
        let _cancel_children = cancellation.clone().drop_guard();
        let mut groups: BTreeMap<String, Vec<Target>> = BTreeMap::new();
        let mut present = BTreeSet::new();
        for thread in self
            .services
            .projections
            .threads_with_pull_requests(None)
            .await?
        {
            let links = thread.pull_requests.clone().flatten().unwrap_or_default();
            for mut link in links
                .into_iter()
                .filter(|link| link.source != ThreadPullRequestLinkSource::StackDismissed)
            {
                if let Some(registry) = &self.identities {
                    let normalized = normalize_pull_request_key(
                        registry.as_ref(),
                        &ThreadPullRequestKey {
                            host: link.host.clone(),
                            repository: link.repository.clone(),
                            number: link.number,
                        },
                        Some(&link.url.0),
                    )?;
                    link.host = normalized.host;
                    link.repository = normalized.repository;
                }
                let Some(watch) = link.watch.clone().flatten() else {
                    continue;
                };
                if changed
                    .as_ref()
                    .is_some_and(|changed| changed != &key(&link))
                {
                    continue;
                }
                let target = Target {
                    thread: thread.clone(),
                    link,
                    watch,
                };
                let life = life_key(&target);
                present.insert(life.clone());
                self.cache
                    .lock()
                    .await
                    .lives
                    .entry(life)
                    .or_insert_with(|| WatchLife::new(&target));
                let group_key = format!("{} {}", json!(thread.project_id), key(&target.link));
                let state = json!(thread.settled_override);
                if target
                    .link
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.state == PullRequestState::Merged)
                    || state == "settled"
                    || thread.settled_at.is_some()
                    || json!(thread.lineage)["relationshipToParent"] == "subagent"
                {
                    if let Err(error) = self.record(&target, None, None, None).await {
                        if matches!(error, Error::Cancelled) {
                            return Err(error);
                        }
                        t3_contracts::log::warn!(
                            error = error.loggable(),
                            "pull request watch stop failed"
                        );
                    } else {
                        let reason = if target
                            .link
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.state == PullRequestState::Merged)
                        {
                            "merged"
                        } else if state == "settled" || thread.settled_at.is_some() {
                            "settled"
                        } else {
                            "subagent"
                        };
                        self.end(&target, reason).await;
                    }
                    continue;
                }
                groups.entry(group_key).or_default().push(target);
            }
        }
        if changed.is_none() {
            let mut cache = self.cache.lock().await;
            let stale: Vec<_> = cache
                .lives
                .keys()
                .filter(|key| !present.contains(*key))
                .cloned()
                .collect();
            for key in stale {
                if let Some(life) = cache.lives.remove(&key) {
                    t3_contracts::log::info!(
                        ended = life.ended_loggable(
                            "stopped",
                            date_ms(&self.services.clock.now().0).unwrap_or_default(),
                            self.booted_at
                        ),
                        "pull request watch ended"
                    );
                }
            }
            cache.reads.retain(|key, _| groups.contains_key(key));
            cache.tails.retain(|key, _| groups.contains_key(key));
            cache.failures.retain(|key, _| groups.contains_key(key));
            cache.groups = groups
                .values()
                .filter_map(|targets| targets.first())
                .map(|target| Ok((key(&target.link), reference(target)?)))
                .collect::<Result<_>>()?;
        }
        let slots = Arc::new(Semaphore::new(4));
        let mut reads = Vec::new();
        for (key, targets) in groups {
            let fingerprint = targets
                .iter()
                .map(|target| snapshot_fingerprint(&target.link))
                .collect::<Result<BTreeSet<_>>>()?
                .into_iter()
                .collect::<Vec<_>>()
                .join("\n");
            let group = Group {
                key,
                targets,
                fingerprint,
            };
            let reactor = self.clone();
            let slots = slots.clone();
            let cancellation = cancellation.clone();
            let changed = changed.is_some();
            reads.push(self.tasks.spawn(async move {
                reactor
                    .scope
                    .run(async { tokio::select! { biased;
                        _ = cancellation.cancelled() => Err(Error::Cancelled),
                        result = async {
                        let host = match reactor
                            .services
                            .pull_requests
                            .watch_fingerprint(reference(&group.targets[0])?)
                            .await
                        {
                            Ok(host) => host,
                            Err(Error::PullRequestHost(PullRequestHostError::RateLimited { .. })) => return Ok(Vec::new()),
                            Err(Error::Cancelled) => return Err(Error::Cancelled),
                            Err(error) => { t3_contracts::log::warn!(error = error.loggable(), "pull request watch fingerprint failed"); None },
                        };
                        if changed && let Some(host) = &host {
                            let previous = reactor.cache.lock().await.reads.get(&group.key).cloned();
                            if previous.as_ref().is_none_or(|previous| previous.host.as_ref().is_none_or(|last| last != host)) {
                                reactor.invalidate(&group.targets[0], true).await?;
                            }
                        }
                        let _permit = slots.acquire().await.map_err(|_| Error::Cancelled)?;
                        reactor.read_group(group, host).await
                    } => result,
                    } })
                    .await
            }));
        }
        let mut held = Vec::new();
        for read in reads {
            match read.await {
                Ok(Ok(wakes)) => held.extend(wakes),
                Ok(Err(Error::Cancelled)) => return Err(Error::Cancelled),
                Ok(Err(error)) => {
                    t3_contracts::log::warn!(
                        error = error.loggable(),
                        "pull request watch check failed"
                    )
                }
                Err(error) => t3_contracts::log::error!(
                    error = crate::error::task_failure(&error),
                    "pull request watch task failed"
                ),
            }
        }
        self.send_held(held).await
    }

    async fn woke(&self, target: &Target) {
        self.cache
            .lock()
            .await
            .lives
            .entry(life_key(target))
            .or_insert_with(|| WatchLife::new(target))
            .wakes += 1;
    }
    async fn end(&self, target: &Target, reason: &'static str) {
        let life = self
            .cache
            .lock()
            .await
            .lives
            .remove(&life_key(target))
            .unwrap_or_else(|| WatchLife::new(target));
        t3_contracts::log::info!(
            ended = life.ended_loggable(
                reason,
                date_ms(&self.services.clock.now().0).unwrap_or_default(),
                self.booted_at
            ),
            "pull request watch ended"
        );
    }
    async fn invalidate(&self, target: &Target, notify: bool) -> Result<()> {
        self.services
            .pull_requests
            .invalidate(
                serde_json::from_value(json!({"reference":reference(target)?}))?,
                notify,
            )
            .await
    }

    async fn read_failed(&self, group: &Group, error: Error) -> Result<Vec<HeldWake>> {
        if matches!(error, Error::Cancelled) {
            return Err(error);
        }
        let mut cache = self.cache.lock().await;
        cache.reads.remove(&group.key);
        match &error {
            Error::PullRequestHost(PullRequestHostError::RateLimited { .. }) => {
                return Ok(Vec::new());
            }
            Error::PullRequestHost(PullRequestHostError::Failed { .. }) => {
                cache.failures.remove(&group.key);
                return Err(error);
            }
            _ => {}
        }
        let failures = cache.failures.entry(group.key.clone()).or_default();
        *failures += 1;
        if *failures < 8 {
            return Err(error);
        }
        drop(cache);
        let mut landed = true;
        for target in &group.targets {
            let number = target.link.number;
            let wake = json!({"text":format!("T3 Code stopped watching pull request #{number} ({}) because it failed to read it from the host 8 times in a row. Check it yourself, and call watch_pull_request only if it is still open.",target.link.url.0),"notification":{"source":{"kind":"monitor"},"outcome":"failed","summary":format!("#{number}: stopped watching, could not read it")}});
            let result = match self.record(target, None, Some(wake), None).await {
                Ok(()) => {
                    self.woke(target).await;
                    Ok(())
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) => self.record(target, None, None, None).await,
            };
            if result.is_ok() {
                self.end(target, "unreadable").await;
            }
            if let Err(error) = result {
                if matches!(error, Error::Cancelled) {
                    return Err(error);
                }
                landed = false;
                t3_contracts::log::warn!(
                    error = error.loggable(),
                    "pull request watch ending failed"
                );
            }
        }
        if landed {
            self.cache.lock().await.failures.remove(&group.key);
        }
        Err(error)
    }

    async fn read_group(
        &self,
        group: Group,
        host: Option<PullRequestWatchFingerprint>,
    ) -> Result<Vec<HeldWake>> {
        let now = self.services.clock.now();
        let now_ms = date_ms(&now.0).ok_or_else(|| Error::Decode {
            entity: "watch clock",
            detail: now.0.clone(),
        })?;
        let last = self.cache.lock().await.reads.get(&group.key).cloned();
        let (detail_due, activity_due) = plan(&group, last.as_ref(), host.as_ref(), now_ms);
        if !detail_due {
            return Ok(Vec::new());
        }
        if last.as_ref().is_none_or(|last| {
            group
                .targets
                .iter()
                .any(|target| !last.watches.contains(&watch_key(target)))
                || host.as_ref().is_some_and(|host| {
                    last.host
                        .as_ref()
                        .is_none_or(|previous| previous.remarks != host.remarks)
                })
        }) {
            self.cache.lock().await.tails.remove(&group.key);
        }
        let reference = reference(&group.targets[0])?;
        if host.is_some() {
            self.invalidate(&group.targets[0], false).await?;
        }
        let (detail, activity) = tokio::join!(
            self.services.pull_requests.detail(reference.clone()),
            async {
                if activity_due {
                    self.services
                        .pull_requests
                        .activity(reference.clone())
                        .await
                        .map(Some)
                } else {
                    Ok(None)
                }
            }
        );
        let detail = match detail {
            Ok(detail) => detail,
            Err(error) => return self.read_failed(&group, error).await,
        };
        if detail.state != PullRequestState::Open || activity.is_ok() {
            let mut cache = self.cache.lock().await;
            for target in &group.targets {
                cache
                    .lives
                    .entry(life_key(target))
                    .or_insert_with(|| WatchLife::new(target))
                    .read(
                        detail
                            .head_sha
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map(|sha| sha.0.as_str()),
                        now_ms,
                    );
            }
        }
        if detail.state != PullRequestState::Open {
            let mut cache = self.cache.lock().await;
            cache.reads.remove(&group.key);
            cache.failures.remove(&group.key);
            drop(cache);
            let mut wakes = Vec::new();
            for target in group.targets {
                if detail.state == PullRequestState::Merged {
                    if let Err(error) = self.record(&target, None, None, None).await {
                        if matches!(error, Error::Cancelled) {
                            return Err(error);
                        }
                        t3_contracts::log::warn!(
                            error = error.loggable(),
                            "pull request watch stop failed"
                        );
                    } else {
                        self.end(&target, "merged").await;
                    }
                } else {
                    let number = target.link.number;
                    let wake = PullRequestWatchWake {
                        text: format!(
                            "Pull request #{number} ({}) was closed, so T3 Code stopped watching it. Call watch_pull_request if it reopens.",
                            target.link.url.0
                        ),
                        notification: serde_json::from_value(
                            json!({"source":{"kind":"monitor"},"outcome":"updated","summary":format!("#{number}: closed, stopped watching")}),
                        )?,
                    };
                    wakes.push(HeldWake {
                        key: group.key.clone(),
                        target,
                        next: None,
                        ended: None,
                        wake,
                        remarks: false,
                        reason: Some("closed"),
                    });
                }
            }
            return Ok(wakes);
        }
        let activity = match activity {
            Ok(activity) => activity,
            Err(error) => return self.read_failed(&group, error).await,
        };
        self.cache.lock().await.failures.remove(&group.key);
        let remarks = match activity {
            Some(activity) => {
                self.read_remarks(
                    &group.key,
                    reference,
                    activity,
                    now_ms,
                    if host.is_some() {
                        FINGERPRINT_REREAD_MS
                    } else {
                        QUIET_REREAD_MS
                    },
                )
                .await?
            }
            None => None,
        };
        let mut cache = self.cache.lock().await;
        let at = if activity_due || last.is_none() {
            cache
                .tails
                .get(&group.key)
                .map_or(now_ms, |tails| tails.fetched_at)
        } else {
            last.as_ref().map_or(now_ms, |last| last.at)
        };
        cache.reads.insert(
            group.key.clone(),
            LastRead {
                at,
                fingerprint: group.fingerprint,
                in_flight: detail.mergeability == PullRequestMergeability::Unknown
                    || detail
                        .checks
                        .iter()
                        .any(|check| check.status == PullRequestCheckStatus::Pending),
                remarks_complete: if activity_due {
                    remarks.is_some()
                } else {
                    last.as_ref().is_some_and(|last| last.remarks_complete)
                },
                watches: group.targets.iter().map(watch_key).collect(),
                host,
            },
        );
        drop(cache);
        let mut held = Vec::new();
        for target in group.targets {
            let report =
                evaluate_pull_request_watch(&target.watch, &detail, remarks.as_deref(), &now)?;
            if report.changes.is_empty() {
                if !watches_equal(&target.watch, &report.next)?
                    && let Err(error) = self.record(&target, Some(&report.next), None, None).await
                {
                    self.cache.lock().await.reads.remove(&group.key);
                    if matches!(error, Error::Cancelled) {
                        return Err(error);
                    }
                    t3_contracts::log::warn!(
                        error = error.loggable(),
                        "pull request watch update failed"
                    );
                }
            } else {
                let wake = pull_request_watch_message(
                    target.link.number,
                    &target.link.url.0,
                    &detail.base_branch.0,
                    report.next.head_sha.as_ref().map(|sha| sha.0.as_str()),
                    &report,
                )?;
                let remarks = report
                    .changes
                    .iter()
                    .any(|change| matches!(change, PullRequestWatchChange::Remarks { .. }));
                held.push(HeldWake {
                    key: group.key.clone(),
                    target,
                    next: (!report.exhausted).then(|| report.next.clone()),
                    ended: report.exhausted.then_some(report.next),
                    wake,
                    remarks,
                    reason: report.exhausted.then_some("comment-limit"),
                });
            }
        }
        Ok(held)
    }

    async fn read_remarks(
        &self,
        key: &str,
        reference: PullRequestRef,
        activity: PullRequestActivity,
        now: i64,
        reread: i64,
    ) -> Result<Option<Vec<PullRequestComment>>> {
        let result = self
            .read_remarks_inner(key, reference, activity, now, reread)
            .await;
        match result {
            Ok(Some(remarks)) => Ok(Some(remarks)),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            other => {
                self.cache.lock().await.tails.remove(key);
                if let Err(error) = other {
                    t3_contracts::log::warn!(
                        error = error.loggable(),
                        "pull request watch comment pagination failed"
                    );
                }
                Ok(None)
            }
        }
    }
    async fn read_remarks_inner(
        &self,
        key: &str,
        reference: PullRequestRef,
        activity: PullRequestActivity,
        now: i64,
        reread: i64,
    ) -> Result<Option<Vec<PullRequestComment>>> {
        if activity.comments_truncated && activity.review_threads_truncated.flatten() != Some(false)
        {
            return Ok(None);
        }
        let visible_through = activity
            .comments
            .iter()
            .filter_map(|comment| {
                date_ms(
                    &comment
                        .edited_at
                        .as_ref()
                        .and_then(Option::as_ref)
                        .unwrap_or(&comment.created_at)
                        .0,
                )
            })
            .max()
            .unwrap_or(0);
        let paginated: Vec<_> = activity
            .review_threads
            .iter()
            .filter(|thread| {
                thread
                    .next_comments_cursor
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some()
            })
            .collect();
        let cached = self.cache.lock().await.tails.get(key).cloned();
        let reuse = cached.as_ref().filter(|cache| {
            now - cache.fetched_at < reread
                && cache.visible_through == visible_through
                && cache.tails.len() == paginated.len()
                && paginated.iter().all(|thread| {
                    cache.tails.get(&thread.id.0).is_some_and(|tail| {
                        tail.count == thread.comment_count.flatten().unwrap_or(0)
                    })
                })
        });
        let mut tails = BTreeMap::new();
        let mut remarks = activity.comments;
        for thread in paginated {
            let count = thread.comment_count.flatten().unwrap_or(0);
            let tail = match reuse
                .and_then(|cache| cache.tails.get(&thread.id.0))
                .cloned()
            {
                Some(tail) => tail,
                None => {
                    let mut comments = BTreeMap::new();
                    let mut cursors = BTreeSet::new();
                    let mut cursor = thread.next_comments_cursor.clone().flatten();
                    let mut hidden = 0;
                    while let Some(current) = cursor {
                        if !cursors.insert(current.0.clone()) {
                            return Ok(None);
                        }
                        let mut input = serde_json::to_value(&reference)?;
                        input["threadId"] = json!(thread.id);
                        input["cursor"] = json!(current);
                        let page = self
                            .services
                            .pull_requests
                            .thread_comments(serde_json::from_value(input)?)
                            .await?;
                        for comment in page.comments {
                            let id = comment.id.0.clone();
                            let mut comment = serde_json::to_value(comment)?;
                            comment["kind"] = json!("review-comment");
                            comment["path"] = json!(thread.path);
                            comment["reviewState"] = Value::Null;
                            comments
                                .insert(id, serde_json::from_value::<PullRequestComment>(comment)?);
                        }
                        hidden += page.hidden_count.flatten().unwrap_or(0);
                        cursor = page.next_cursor;
                    }
                    if thread.comments.len() as u64 + comments.len() as u64 + hidden < count {
                        return Ok(None);
                    }
                    Tail {
                        count,
                        comments: comments.into_values().collect(),
                    }
                }
            };
            remarks.extend(tail.comments.iter().cloned());
            tails.insert(thread.id.0.clone(), tail);
        }
        self.cache.lock().await.tails.insert(
            key.into(),
            ThreadTails {
                fetched_at: reuse.map_or(now, |cache| cache.fetched_at),
                visible_through,
                tails,
            },
        );
        remarks.sort_by(|left, right| left.created_at.0.cmp(&right.created_at.0));
        Ok(Some(remarks))
    }

    fn change(
        target: &Target,
        next: Option<&ThreadPullRequestWatch>,
        ended: Option<&ThreadPullRequestWatch>,
    ) -> Result<Value> {
        let mut change = json!({"host":target.link.host,"repository":target.link.repository,"number":target.link.number,"startedAt":target.watch.started_at,"watch":next});
        if let Some(pending) = serde_json::to_value(&target.watch)?.get("checksPending") {
            change["checksPendingBefore"] = pending.clone();
        }
        if let Some(ended) = ended {
            change["endedWatch"] = json!(ended);
        }
        Ok(change)
    }
    async fn record(
        &self,
        target: &Target,
        next: Option<&ThreadPullRequestWatch>,
        wake: Option<Value>,
        ended: Option<&ThreadPullRequestWatch>,
    ) -> Result<()> {
        let id = self.services.ids.next(IdKind::Command);
        let thread_id: ThreadId = serde_json::from_value(json!(target.thread.id))?;
        let mut command = Self::change(target, next, ended)?;
        command["type"] = json!("thread.pull-request-watch.sync");
        command["commandId"] = json!(format!("server:pr-watch:{}:{id}", thread_id.0));
        command["threadId"] = json!(target.thread.id);
        if let Some(mut wake) = wake {
            wake["messageId"] = json!(format!("message:pr-watch:{id}"));
            command["wake"] = wake;
        }
        self.services
            .commands
            .dispatch(serde_json::from_value(command)?)
            .await?;
        Ok(())
    }
    async fn send_held(&self, wakes: Vec<HeldWake>) -> Result<()> {
        let mut threads: BTreeMap<String, Vec<HeldWake>> = BTreeMap::new();
        for wake in wakes {
            threads
                .entry(json!(wake.target.thread.id).to_string())
                .or_default()
                .push(wake);
        }
        for wakes in threads.into_values() {
            if wakes.len() > 1 {
                match self.send_together(&wakes).await {
                    Ok(()) => continue,
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(_) => {}
                }
            }
            for item in wakes {
                let mut wake = serde_json::to_value(&item.wake)?;
                wake["includesRemarks"] = json!(item.remarks);
                if let Err(error) = self
                    .record(
                        &item.target,
                        item.next.as_ref(),
                        Some(wake),
                        item.ended.as_ref(),
                    )
                    .await
                {
                    if matches!(error, Error::Cancelled) {
                        return Err(error);
                    }
                    self.cache.lock().await.reads.remove(&item.key);
                    t3_contracts::log::warn!(
                        error = error.loggable(),
                        "pull request watch update failed"
                    );
                } else {
                    self.woke(&item.target).await;
                    if let Some(reason) = item.reason {
                        self.end(&item.target, reason).await;
                    }
                }
            }
        }
        Ok(())
    }
    async fn send_together(&self, items: &[HeldWake]) -> Result<()> {
        let first = &items[0];
        let others = items[1..]
            .iter()
            .map(|item| {
                let mut change =
                    Self::change(&item.target, item.next.as_ref(), item.ended.as_ref())?;
                if item.remarks {
                    change["includesRemarks"] = json!(true);
                }
                Ok(change)
            })
            .collect::<Result<Vec<_>>>()?;
        let combined = combine_pull_request_watch_wakes(
            first.wake.clone(),
            &items[1..]
                .iter()
                .map(|item| item.wake.clone())
                .collect::<Vec<_>>(),
        )?;
        let id = self.services.ids.next(IdKind::Command);
        let thread_id: ThreadId = serde_json::from_value(json!(first.target.thread.id))?;
        let mut command = Self::change(&first.target, first.next.as_ref(), first.ended.as_ref())?;
        command["type"] = json!("thread.pull-request-watch.sync");
        command["commandId"] = json!(format!("server:pr-watch:{}:{id}", thread_id.0));
        command["threadId"] = json!(first.target.thread.id);
        command["others"] = json!(others);
        let mut wake = serde_json::to_value(combined)?;
        wake["messageId"] = json!(format!("message:pr-watch:{id}"));
        if first.remarks {
            wake["includesRemarks"] = json!(true);
        }
        wake["sections"] = json!(items.iter().map(|item| json!({"text":item.wake.text,"outcome":item.wake.notification.outcome,"summary":item.wake.notification.summary})).collect::<Vec<_>>());
        command["wake"] = wake;
        self.services
            .commands
            .dispatch(serde_json::from_value(command)?)
            .await?;
        for item in items {
            self.woke(&item.target).await;
            if let Some(reason) = item.reason {
                self.end(&item.target, reason).await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod diagnostics {
    use super::*;
    #[test]
    fn watch_lifetime_tracks_reads_pushes_quiet_time_and_successful_wakes() {
        let mut life = WatchLife {
            thread_id: json!("thread"),
            pull_request: "host/owner/repo#42".into(),
            started_at: 0,
            head_sha: Some("a".into()),
            pushed_at: 0,
            longest_quiet_ms: 0,
            wakes: 0,
            reads: 0,
        };
        life.read(None, 60_000);
        life.read(Some("b"), 180_000);
        life.read(Some("c"), 240_000);
        life.wakes += 1;
        assert_eq!(
            life.ended("merged", 300_000, 1),
            json!({"threadId":"thread","pullRequest":"host/owner/repo#42","reason":"merged","minutes":5,"quietMinutes":1,"longestQuietMinutes":3,"wakes":1,"reads":3,"partial":true})
        );
        assert_eq!(life.ended("stopped", 0, 0)["partial"], false);
    }
}
