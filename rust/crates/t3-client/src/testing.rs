//! Deterministic host and server scripts; no wall-clock sleeps or network.
#[cfg(any(test, feature = "testing"))]
pub mod device_hub;
#[cfg(any(test, feature = "testing"))]
pub mod environment;
/// Wire method kind for registering scripted handlers on a fake environment.
#[cfg(any(test, feature = "testing"))]
pub use t3_rpc::{CallKind, Frame};
#[cfg(test)]
mod relay_tests;
#[cfg(test)]
mod removal_tests;
#[cfg(test)]
mod route_policy_tests;
#[cfg(test)]
mod terminal_tests;
use crate::{
    ClientError,
    platform::*,
    rpc::{RpcEndpoint, RpcMethod},
    types::{EnvironmentId, Generation, ThreadKey},
};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    future::LocalBoxFuture,
    stream::LocalBoxStream,
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll},
};
#[derive(Clone, Default)]
pub struct FakePlatform {
    inner: Rc<FakeInner>,
}
type StoredValues = BTreeMap<StorageKey, Vec<u8>>;
type Sleepers = Vec<(u64, u64, oneshot::Sender<()>)>;
/// A scripted audio host. It never touches a real device: capture replays queued chunks.
#[derive(Default)]
struct FakeAudio {
    supported: bool,
    /// `None` until the user answers the first prompt.
    permission: Option<bool>,
    deny_prompt: bool,
    open_error: Option<MicrophoneError>,
    sample_rate: u32,
    devices: Vec<HostMicrophone>,
    chunks: VecDeque<Result<Option<Vec<f32>>, MicrophoneError>>,
    live: Option<mpsc::UnboundedReceiver<Result<Option<Vec<f32>>, MicrophoneError>>>,
    permission_prompts: u64,
    enumerations: u64,
    opened: Vec<String>,
    capture_stops: u64,
    played: Vec<MimeData>,
    stopped_audio: u64,
    play_fails: bool,
    /// Holds the next open until the test releases it.
    open_gate: Option<oneshot::Receiver<()>>,
    /// Playback lasts until stopped, instead of ending at once.
    hold_playback: bool,
    playback_end: Option<oneshot::Sender<()>>,
    /// Each playback lasts, even past `StopAudio`, until the test ends it.
    manual_playback_end: bool,
    playback_ends: Vec<Option<oneshot::Sender<()>>>,
}
struct FakeMicrophoneCapture {
    owner: Weak<FakeInner>,
    sample_rate: u32,
    chunks: VecDeque<Result<Option<Vec<f32>>, MicrophoneError>>,
    live: Option<mpsc::UnboundedReceiver<Result<Option<Vec<f32>>, MicrophoneError>>>,
    stopped: bool,
}
impl Drop for FakeMicrophoneCapture {
    /// Dropping a capture releases the device, as hosts must.
    fn drop(&mut self) {
        if !self.stopped
            && let Some(owner) = self.owner.upgrade()
        {
            owner.audio.borrow_mut().capture_stops += 1;
        }
    }
}
impl MicrophoneCapture for FakeMicrophoneCapture {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn next_chunk(&mut self) -> LocalBoxFuture<'_, Result<Option<Vec<f32>>, MicrophoneError>> {
        async move {
            if self.stopped {
                return Ok(None);
            }
            if let Some(chunk) = self.chunks.pop_front() {
                return chunk;
            }
            match self.live.as_mut() {
                // A live script that has nothing yet keeps the capture open, like a quiet room.
                Some(live) => live.next().await.unwrap_or(Ok(None)),
                None => futures::future::pending().await,
            }
        }
        .boxed_local()
    }
    fn stop(&mut self) -> LocalBoxFuture<'_, ()> {
        async move {
            if !self.stopped {
                self.stopped = true;
                self.live = None;
                self.chunks.clear();
                if let Some(owner) = self.owner.upgrade() {
                    owner.audio.borrow_mut().capture_stops += 1;
                }
            }
        }
        .boxed_local()
    }
}
/// Runs as the fake host receives a `BrowserImportRun`.
type ImportHook = Rc<dyn Fn(&crate::platform::BrowserImportRequest)>;

#[derive(Default)]
struct FakeInner {
    ordinary: RefCell<StoredValues>,
    secure: RefCell<StoredValues>,
    epoch: Cell<u64>,
    ticks: Cell<u64>,
    random: Cell<u8>,
    sleepers: RefCell<Sleepers>,
    timer_id: Cell<u64>,
    write_count: Cell<u64>,
    next_transaction: RefCell<Option<oneshot::Receiver<()>>>,
    fail_removal_in: RefCell<Option<String>>,
    fail_transaction_in: RefCell<Option<String>>,
    /// The record whose next read fails.
    fail_read: RefCell<Option<String>>,
    /// Reads and listings of the secure store.
    secure_reads: Cell<usize>,
    http: RefCell<VecDeque<Result<HttpResponse, PlatformError>>>,
    http_requests: RefCell<Vec<HttpRequest>>,
    sockets: RefCell<VecDeque<ScriptedSocket>>,
    host: RefCell<VecDeque<Result<HostReply, PlatformError>>>,
    opened_urls: RefCell<Vec<String>>,
    import_requests: RefCell<Vec<crate::platform::BrowserImportRequest>>,
    /// Replies to the import host actions only, so other host actions cannot take them.
    import_replies: RefCell<VecDeque<Result<HostReply, PlatformError>>>,
    import_hook: RefCell<Option<ImportHook>>,
    events: RefCell<Vec<mpsc::UnboundedSender<PlatformEvent>>>,
    route_policies: RefCell<Vec<crate::navigation::RoutePolicy>>,
    audio: RefCell<FakeAudio>,
}
impl FakePlatform {
    /// Pause the next transaction before it checks its conditions.
    pub fn defer_transaction(&self) -> oneshot::Sender<()> {
        let (release, wait) = oneshot::channel();
        assert!(self.inner.next_transaction.replace(Some(wait)).is_none());
        release
    }

    /// Fail the next transaction that removes a record in this namespace.
    pub fn fail_next_removal(&self, namespace: &str) {
        self.inner.fail_removal_in.replace(Some(namespace.into()));
    }

    /// Fail the next transaction that writes to this namespace.
    pub fn fail_next_transaction_in(&self, namespace: &str) {
        self.inner
            .fail_transaction_in
            .replace(Some(namespace.into()));
    }

    /// Fail the next read of the record `record` (in any namespace).
    pub fn fail_next_read(&self, record: &str) {
        self.inner.fail_read.replace(Some(record.into()));
    }

    /// How many times the secure store was read or listed.
    pub fn secure_reads(&self) -> usize {
        self.inner.secure_reads.get()
    }

    /// Every route policy the client published, in order.
    pub fn route_policies(&self) -> Vec<crate::navigation::RoutePolicy> {
        self.inner.route_policies.borrow().clone()
    }
    pub fn advance(&self, milliseconds: u64) {
        self.inner.epoch.set(self.inner.epoch.get() + milliseconds);
        self.inner.ticks.set(self.inner.ticks.get() + milliseconds);
        let mut ready = Vec::new();
        self.inner.sleepers.borrow_mut().retain_mut(|(_, due, tx)| {
            if *due <= self.inner.ticks.get() {
                let (replacement, _) = oneshot::channel();
                ready.push(std::mem::replace(tx, replacement));
                false
            } else {
                true
            }
        });
        for tx in ready {
            let _ = tx.send(());
        }
    }
    pub fn push_http(&self, response: Result<HttpResponse, PlatformError>) {
        self.inner.http.borrow_mut().push_back(response);
    }
    pub fn http_requests(&self) -> Vec<HttpRequest> {
        self.inner.http_requests.borrow().clone()
    }
    pub fn pending_timers(&self) -> usize {
        self.inner.sleepers.borrow().len()
    }
    pub fn storage_write_count(&self) -> u64 {
        self.inner.write_count.get()
    }
    pub fn push_socket(&self, socket: ScriptedSocket) {
        self.inner.sockets.borrow_mut().push_back(socket);
    }
    pub fn opened_urls(&self) -> Vec<String> {
        self.inner.opened_urls.borrow().clone()
    }

    /// Runs `hook` as the host receives each `BrowserImportRun`, before it answers.
    pub fn on_import(&self, hook: impl Fn(&crate::platform::BrowserImportRequest) + 'static) {
        *self.inner.import_hook.borrow_mut() = Some(Rc::new(hook));
    }
    /// Queues the reply to the next `BrowserImportSources` or `BrowserImportRun`.
    pub fn push_import_reply(&self, response: Result<HostReply, PlatformError>) {
        self.inner.import_replies.borrow_mut().push_back(response);
    }
    /// Every `BrowserImportRun` the client sent to the host, in order.
    pub fn import_requests(&self) -> Vec<crate::platform::BrowserImportRequest> {
        self.inner.import_requests.borrow().clone()
    }
    pub fn push_host(&self, response: Result<HostReply, PlatformError>) {
        self.inner.host.borrow_mut().push_back(response);
    }
    /// Adds fake audio inputs. Their ids and labels stay hidden until permission is granted.
    pub fn set_microphones(&self, supported: bool, devices: Vec<HostMicrophone>) {
        {
            let mut audio = self.inner.audio.borrow_mut();
            audio.supported = supported;
            audio.devices = devices;
            if audio.sample_rate == 0 {
                audio.sample_rate = 16_000;
            }
        }
        self.emit(PlatformEvent::AudioDevicesChanged);
    }
    /// Replaces the inputs without announcing it, as a host that missed the change would.
    pub fn swap_microphones_quietly(&self, devices: Vec<HostMicrophone>) {
        self.inner.audio.borrow_mut().devices = devices;
    }
    /// Holds the next microphone open until the returned sender fires (or is dropped).
    pub fn hold_microphone_open(&self) -> oneshot::Sender<()> {
        let (release, wait) = oneshot::channel();
        self.inner.audio.borrow_mut().open_gate = Some(wait);
        release
    }
    pub fn set_microphone_permission(&self, permission: Option<bool>) {
        self.inner.audio.borrow_mut().permission = permission;
    }
    /// The next permission prompt is refused.
    pub fn deny_microphone_prompt(&self) {
        self.inner.audio.borrow_mut().deny_prompt = true;
    }
    pub fn fail_microphone_open(&self, error: MicrophoneError) {
        self.inner.audio.borrow_mut().open_error = Some(error);
    }
    pub fn set_microphone_sample_rate(&self, sample_rate: u32) {
        self.inner.audio.borrow_mut().sample_rate = sample_rate;
    }
    /// Queues chunks for the next capture: `Ok(None)` ends it as an unplugged input would.
    pub fn push_microphone_chunks(
        &self,
        chunks: impl IntoIterator<Item = Result<Option<Vec<f32>>, MicrophoneError>>,
    ) {
        self.inner.audio.borrow_mut().chunks.extend(chunks);
    }
    /// Feeds the next capture chunk by chunk after its queued chunks run out.
    pub fn live_microphone(
        &self,
    ) -> mpsc::UnboundedSender<Result<Option<Vec<f32>>, MicrophoneError>> {
        let (send, receive) = mpsc::unbounded();
        self.inner.audio.borrow_mut().live = Some(receive);
        send
    }
    pub fn microphone_permission_prompts(&self) -> u64 {
        self.inner.audio.borrow().permission_prompts
    }
    pub fn microphone_enumerations(&self) -> u64 {
        self.inner.audio.borrow().enumerations
    }
    /// The device ids captures were opened with, empty for the system default.
    pub fn opened_microphones(&self) -> Vec<String> {
        self.inner.audio.borrow().opened.clone()
    }
    pub fn microphone_capture_stops(&self) -> u64 {
        self.inner.audio.borrow().capture_stops
    }
    pub fn played_audio(&self) -> Vec<MimeData> {
        self.inner.audio.borrow().played.clone()
    }
    pub fn stopped_audio(&self) -> u64 {
        self.inner.audio.borrow().stopped_audio
    }
    /// Playback keeps going until `StopAudio`, as a long clip would.
    pub fn hold_audio_playback(&self) {
        self.inner.audio.borrow_mut().hold_playback = true;
    }
    /// Each playback lasts until [`Self::end_playback`] ends it, even after `StopAudio`, as a
    /// host that answers the stop before the clip's own end would.
    pub fn end_playbacks_manually(&self) {
        self.inner.audio.borrow_mut().manual_playback_end = true;
    }
    /// Ends the `index`th playback since playbacks became manual.
    pub fn end_playback(&self, index: usize) {
        let end = self
            .inner
            .audio
            .borrow_mut()
            .playback_ends
            .get_mut(index)
            .and_then(Option::take);
        if let Some(end) = end {
            let _ = end.send(());
        }
    }
    /// Fails the `index`th playback since playbacks became manual.
    pub fn fail_playback(&self, index: usize) {
        if let Some(end) = self.inner.audio.borrow_mut().playback_ends.get_mut(index) {
            end.take();
        }
    }
    pub fn fail_audio_playback(&self) {
        self.inner.audio.borrow_mut().play_fails = true;
    }
    pub fn emit(&self, event: PlatformEvent) {
        self.inner
            .events
            .borrow_mut()
            .retain(|tx| tx.unbounded_send(event.clone()).is_ok());
    }
    fn values(&self, area: StorageArea) -> &RefCell<StoredValues> {
        match area {
            StorageArea::Ordinary => &self.inner.ordinary,
            StorageArea::Secure => &self.inner.secure,
        }
    }
}
struct FakeTimer {
    owner: Weak<FakeInner>,
    id: u64,
    receiver: oneshot::Receiver<()>,
}
impl Future for FakeTimer {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        Pin::new(&mut self.receiver).poll(cx).map(|_| ())
    }
}
impl Drop for FakeTimer {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner
                .sleepers
                .borrow_mut()
                .retain(|(id, _, _)| *id != self.id);
        }
    }
}
impl Storage for FakePlatform {
    fn transaction(&self, transaction: StorageTransaction) -> HostFuture<'_, bool> {
        async move {
            let wait = self.inner.next_transaction.borrow_mut().take();
            if let Some(wait) = wait {
                wait.await.map_err(|_| PlatformError::Cancelled)?;
            }
            let mut fail_transaction_in = self.inner.fail_transaction_in.borrow_mut();
            if fail_transaction_in.as_ref().is_some_and(|namespace| {
                transaction
                    .ordinary
                    .iter()
                    .any(|write| &write.key.namespace == namespace)
            }) {
                fail_transaction_in.take();
                return Err(PlatformError::Storage("fixture transaction failed".into()));
            }
            let mut fail_removal_in = self.inner.fail_removal_in.borrow_mut();
            if fail_removal_in.as_ref().is_some_and(|namespace| {
                transaction
                    .ordinary
                    .iter()
                    .any(|write| &write.key.namespace == namespace && write.value.is_none())
            }) {
                fail_removal_in.take();
                return Err(PlatformError::Storage("fixture removal failed".into()));
            }
            let mut ordinary = self.inner.ordinary.borrow_mut();
            let mut secure = self.inner.secure.borrow_mut();
            for condition in transaction.conditions {
                let values = match condition.area {
                    StorageArea::Ordinary => &ordinary,
                    StorageArea::Secure => &secure,
                };
                if values.get(&condition.key) != condition.expected.as_ref() {
                    return Ok(false);
                }
            }
            for (values, writes) in [
                (&mut ordinary, transaction.ordinary),
                (&mut secure, transaction.secure),
            ] {
                for write in writes {
                    if let Some(value) = write.value {
                        values.insert(write.key, value);
                    } else {
                        values.remove(&write.key);
                    }
                }
            }
            Ok(true)
        }
        .boxed_local()
    }
    fn get(&self, area: StorageArea, key: StorageKey) -> HostFuture<'_, Option<Vec<u8>>> {
        async move {
            if area == StorageArea::Secure {
                self.inner
                    .secure_reads
                    .set(self.inner.secure_reads.get() + 1);
            }
            let failing = self.inner.fail_read.borrow().as_deref() == Some(key.record.as_str());
            if failing {
                self.inner.fail_read.replace(None);
                return Err(PlatformError::Storage("scripted read failure".into()));
            }
            Ok(self.values(area).borrow().get(&key).cloned())
        }
        .boxed_local()
    }
    fn write(&self, area: StorageArea, writes: Vec<StorageWrite>) -> HostFuture<'_, ()> {
        async move {
            self.inner.write_count.set(self.inner.write_count.get() + 1);
            let mut values = self.values(area).borrow_mut();
            for write in writes {
                if let Some(value) = write.value {
                    values.insert(write.key, value);
                } else {
                    values.remove(&write.key);
                }
            }
            Ok(())
        }
        .boxed_local()
    }
    fn list(&self, area: StorageArea, namespace: String) -> HostFuture<'_, Vec<StorageKey>> {
        async move {
            if area == StorageArea::Secure {
                self.inner
                    .secure_reads
                    .set(self.inner.secure_reads.get() + 1);
            }
            Ok(self
                .values(area)
                .borrow()
                .keys()
                .filter(|k| k.namespace == namespace)
                .cloned()
                .collect())
        }
        .boxed_local()
    }
}
impl Platform for FakePlatform {
    fn now_epoch_ms(&self) -> u64 {
        self.inner.epoch.get()
    }
    fn monotonic_ms(&self) -> u64 {
        self.inner.ticks.get()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, PlatformError> {
        Ok((0..length)
            .map(|_| {
                let v = self.inner.random.get();
                self.inner.random.set(v.wrapping_add(1));
                v
            })
            .collect())
    }
    fn sleep(&self, milliseconds: u64) -> LocalBoxFuture<'_, ()> {
        let (tx, rx) = oneshot::channel();
        let id = self.inner.timer_id.get() + 1;
        self.inner.timer_id.set(id);
        self.inner
            .sleepers
            .borrow_mut()
            .push((id, self.monotonic_ms() + milliseconds, tx));
        FakeTimer {
            owner: Rc::downgrade(&self.inner),
            id,
            receiver: rx,
        }
        .boxed_local()
    }
    fn yield_to_host(&self) -> LocalBoxFuture<'_, ()> {
        futures::future::ready(()).boxed_local()
    }
    fn set_route_policy(&self, policy: crate::navigation::RoutePolicy) {
        self.inner.route_policies.borrow_mut().push(policy);
    }
    fn events(&self) -> LocalBoxStream<'static, PlatformEvent> {
        let (tx, rx) = mpsc::unbounded();
        self.inner.events.borrow_mut().push(tx);
        rx.boxed_local()
    }
    fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        async move {
            self.inner.http_requests.borrow_mut().push(request.clone());
            let response = self
                .inner
                .http
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(PlatformError::Network("unscripted HTTP".into())))?;
            if response.body.len() > request.max_response_bytes {
                return Err(PlatformError::TooLarge);
            }
            Ok(response)
        }
        .boxed_local()
    }
    fn websocket(&self, _request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        async move {
            let socket = self
                .inner
                .sockets
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| PlatformError::Network("unscripted socket".into()))?;
            Ok(Box::new(socket) as Box<dyn WebSocket>)
        }
        .boxed_local()
    }
    fn enumerate_microphones(&self) -> HostFuture<'_, Vec<HostMicrophone>> {
        let mut audio = self.inner.audio.borrow_mut();
        audio.enumerations += 1;
        let granted = audio.permission == Some(true);
        let devices = audio
            .devices
            .iter()
            .map(|device| {
                if granted {
                    device.clone()
                } else {
                    HostMicrophone {
                        device_id: String::new(),
                        label: String::new(),
                    }
                }
            })
            .collect();
        async move { Ok(devices) }.boxed_local()
    }
    fn open_microphone(
        &self,
        device_id: String,
    ) -> LocalBoxFuture<'_, Result<Box<dyn MicrophoneCapture>, MicrophoneError>> {
        let gate = self.inner.audio.borrow_mut().open_gate.take();
        let open = move || {
            let mut audio = self.inner.audio.borrow_mut();
            if !audio.supported {
                return Err(MicrophoneError::Unsupported);
            }
            if audio.permission.is_none() {
                audio.permission_prompts += 1;
                audio.permission = Some(!std::mem::take(&mut audio.deny_prompt));
            }
            if audio.permission != Some(true) {
                return Err(MicrophoneError::Denied);
            }
            if let Some(error) = audio.open_error.take() {
                return Err(error);
            }
            if audio.devices.is_empty() {
                return Err(MicrophoneError::NotFound);
            }
            audio.opened.push(device_id);
            Ok(Box::new(FakeMicrophoneCapture {
                owner: Rc::downgrade(&self.inner),
                sample_rate: audio.sample_rate,
                chunks: std::mem::take(&mut audio.chunks),
                live: audio.live.take(),
                stopped: false,
            }) as Box<dyn MicrophoneCapture>)
        };
        // Without a gate the host answers at once; a held open reaches the device only once
        // released, so dropping it first never opens anything.
        match gate {
            None => {
                let result = open();
                async move { result }.boxed_local()
            }
            Some(gate) => async move {
                let _ = gate.await;
                open()
            }
            .boxed_local(),
        }
    }
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        async move {
            let import = matches!(
                action,
                HostAction::BrowserImportSources | HostAction::BrowserImportRun(_)
            );
            match action {
                HostAction::OpenUrl(url) => {
                    self.inner.opened_urls.borrow_mut().push(url);
                }
                HostAction::PlayAudio(data) if self.inner.host.borrow().is_empty() => {
                    let ended = {
                        let mut audio = self.inner.audio.borrow_mut();
                        if audio.play_fails {
                            return Err(PlatformError::InvalidData("audio playback failed".into()));
                        }
                        audio.played.push(data);
                        if audio.manual_playback_end {
                            let (end, ended) = oneshot::channel();
                            audio.playback_ends.push(Some(end));
                            Some(ended)
                        } else {
                            audio.hold_playback.then(|| {
                                let (end, ended) = oneshot::channel();
                                audio.playback_end = Some(end);
                                ended
                            })
                        }
                    };
                    if let Some(ended) = ended
                        && ended.await.is_err()
                        && self.inner.audio.borrow().manual_playback_end
                    {
                        return Err(PlatformError::InvalidData("audio playback failed".into()));
                    }
                    return Ok(HostReply::Unit);
                }
                HostAction::StopAudio if self.inner.host.borrow().is_empty() => {
                    let mut audio = self.inner.audio.borrow_mut();
                    audio.stopped_audio += 1;
                    if let Some(end) = audio.playback_end.take() {
                        let _ = end.send(());
                    }
                    return Ok(HostReply::Unit);
                }
                HostAction::BrowserImportRun(request) => {
                    let hook = self.inner.import_hook.borrow().clone();
                    if let Some(hook) = hook {
                        hook(&request);
                    }
                    self.inner.import_requests.borrow_mut().push(request);
                }
                _ => {}
            }
            if import && let Some(reply) = self.inner.import_replies.borrow_mut().pop_front() {
                return reply;
            }
            self.inner
                .host
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(PlatformError::Unsupported("unscripted host action".into())))
        }
        .boxed_local()
    }
}
#[derive(Clone, Default)]
pub struct ScriptedSocket {
    pub incoming: Rc<RefCell<VecDeque<Result<t3_rpc::Frame, PlatformError>>>>,
    pub sent: Rc<RefCell<Vec<t3_rpc::Frame>>>,
    closed: Rc<Cell<bool>>,
}
impl WebSocket for ScriptedSocket {
    fn send(&mut self, frame: t3_rpc::Frame) -> HostFuture<'_, ()> {
        async move {
            if self.closed.get() {
                return Err(PlatformError::Closed);
            }
            self.sent.borrow_mut().push(frame);
            Ok(())
        }
        .boxed_local()
    }
    fn receive(&mut self) -> HostFuture<'_, Option<t3_rpc::Frame>> {
        async move {
            if self.closed.get() {
                return Ok(None);
            }
            self.incoming.borrow_mut().pop_front().transpose()
        }
        .boxed_local()
    }
    fn close(&mut self) -> HostFuture<'_, ()> {
        async move {
            self.closed.set(true);
            Ok(())
        }
        .boxed_local()
    }
}
#[derive(Clone)]
pub enum ServerDelivery {
    Shell {
        environment: EnvironmentId,
        session: Generation,
        item: t3_contracts::orchestration_v2::OrchestrationV2ShellStreamItem,
    },
    Thread {
        key: ThreadKey,
        session: Generation,
        item: t3_contracts::orchestration_v2::OrchestrationV2ThreadStreamItem,
    },
}
#[derive(Default)]
pub struct ScriptedConnection {
    pub deliveries: VecDeque<ServerDelivery>,
}
impl ScriptedConnection {
    pub fn drain(&mut self, store: &crate::ClientStore) -> Result<(), ClientError> {
        while let Some(delivery) = self.deliveries.pop_front() {
            match delivery {
                ServerDelivery::Shell {
                    environment,
                    session,
                    item,
                } => {
                    store.apply_shell(&environment, session, vec![item]);
                }
                ServerDelivery::Thread { key, session, item } => {
                    store.apply_thread(key, session, vec![item])?;
                }
            }
        }
        Ok(())
    }
}
pub struct RpcScript {
    pub method: String,
    pub input: Value,
    pub replies: Vec<Result<Value, ClientError>>,
}
#[derive(Default)]
pub struct ScriptedRpc {
    pub scripts: RefCell<VecDeque<RpcScript>>,
}
impl ScriptedRpc {
    fn take<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> Result<Vec<Result<Value, ClientError>>, ClientError> {
        let script = self
            .scripts
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| ClientError::ScriptMismatch("missing RPC script".into()))?;
        if script.method != M::NAME || script.input != serde_json::to_value(input)? {
            return Err(ClientError::ScriptMismatch(M::NAME.into()));
        }
        Ok(script.replies)
    }
}
impl RpcEndpoint for ScriptedRpc {
    fn call<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, ClientError>> {
        let replies = self.take::<M>(input);
        async move {
            let mut replies = replies?;
            if replies.len() != 1 {
                return Err(ClientError::ScriptMismatch("unary reply count".into()));
            }
            Ok(serde_json::from_value(replies.remove(0)?)?)
        }
        .boxed_local()
    }
    fn subscribe<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxStream<'static, Result<M::Output, ClientError>> {
        let replies = self.take::<M>(input).unwrap_or_else(|e| vec![Err(e)]);
        futures::stream::iter(
            replies
                .into_iter()
                .map(|v| v.and_then(|v| Ok(serde_json::from_value(v)?))),
        )
        .boxed_local()
    }
}

type SnapshotReplies<T> = RefCell<VecDeque<LocalBoxFuture<'static, Result<T, ClientError>>>>;
#[derive(Default)]
pub struct ScriptedSnapshots {
    shell: SnapshotReplies<crate::state::sync::ShellLoadResult>,
    thread: SnapshotReplies<crate::state::sync::ThreadLoadResult>,
    history: SnapshotReplies<t3_contracts::orchestration_v2::OrchestrationV2ThreadHistoryPage>,
    pub shell_requests: RefCell<Vec<crate::state::sync::ShellSnapshotOptions>>,
    pub thread_requests: RefCell<Vec<crate::types::ThreadId>>,
    pub history_requests: RefCell<Vec<crate::state::sync::HistoryQuery>>,
}

impl ScriptedSnapshots {
    pub fn push_shell(
        &self,
        reply: LocalBoxFuture<'static, Result<crate::state::sync::ShellLoadResult, ClientError>>,
    ) {
        self.shell.borrow_mut().push_back(reply);
    }
    pub fn push_thread(
        &self,
        reply: LocalBoxFuture<'static, Result<crate::state::sync::ThreadLoadResult, ClientError>>,
    ) {
        self.thread.borrow_mut().push_back(reply);
    }
    pub fn push_history(
        &self,
        reply: LocalBoxFuture<
            'static,
            Result<t3_contracts::orchestration_v2::OrchestrationV2ThreadHistoryPage, ClientError>,
        >,
    ) {
        self.history.borrow_mut().push_back(reply);
    }
}

impl crate::state::sync::SnapshotSource for ScriptedSnapshots {
    fn shell(
        &self,
        options: crate::state::sync::ShellSnapshotOptions,
    ) -> LocalBoxFuture<'_, Result<crate::state::sync::ShellLoadResult, ClientError>> {
        self.shell_requests.borrow_mut().push(options);
        self.shell.borrow_mut().pop_front().unwrap_or_else(|| {
            futures::future::ready(Err(ClientError::ScriptMismatch(
                "missing shell snapshot script".into(),
            )))
            .boxed_local()
        })
    }
    fn thread(
        &self,
        thread: crate::types::ThreadId,
    ) -> LocalBoxFuture<'_, Result<crate::state::sync::ThreadLoadResult, ClientError>> {
        self.thread_requests.borrow_mut().push(thread);
        self.thread.borrow_mut().pop_front().unwrap_or_else(|| {
            futures::future::ready(Err(ClientError::ScriptMismatch(
                "missing thread snapshot script".into(),
            )))
            .boxed_local()
        })
    }
    fn history(
        &self,
        query: crate::state::sync::HistoryQuery,
    ) -> LocalBoxFuture<
        '_,
        Result<t3_contracts::orchestration_v2::OrchestrationV2ThreadHistoryPage, ClientError>,
    > {
        self.history_requests.borrow_mut().push(query);
        self.history.borrow_mut().pop_front().unwrap_or_else(|| {
            futures::future::ready(Err(ClientError::ScriptMismatch(
                "missing history snapshot script".into(),
            )))
            .boxed_local()
        })
    }
}
