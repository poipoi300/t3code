//! A scripted device hub for the mirror's tests: no network, no real devices.
//!
//! `HubPlatform` answers every `/api/device-hub/…` request from a script and gives sockets a live
//! receive that waits for the test, which `FakePlatform`'s scripted sockets cannot.

use super::FakePlatform;
use crate::platform::{
    HostAction, HostFuture, HostReply, HttpRequest, HttpResponse, Platform, PlatformError,
    PlatformEvent, SocketClose, SocketRequest, Storage, StorageArea, StorageKey,
    StorageTransaction, StorageWrite, WebSocket,
};
use futures::{
    FutureExt, StreamExt, channel::mpsc, future::LocalBoxFuture, stream::LocalBoxStream,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};
use t3_rpc::Frame;

#[derive(Debug, Clone)]
pub enum HubReply {
    Body(Vec<u8>),
    /// Any status with a body.
    Response(u16, Vec<u8>),
    Status(u16),
    Fail(PlatformError),
    /// Never answers: the request stays pending until dropped.
    Hang,
}

type SocketReceiver = mpsc::UnboundedReceiver<Result<Frame, PlatformError>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubRequest {
    pub method: String,
    pub url: String,
    pub max_response_bytes: usize,
    pub body: Vec<u8>,
    pub credentials: crate::platform::Credentials,
}

#[derive(Default)]
struct HubState {
    stills: RefCell<VecDeque<HubReply>>,
    /// Replies for requests whose URL contains the fragment, ahead of `stills`.
    routed: RefCell<Vec<(String, VecDeque<HubReply>)>>,
    requests: RefCell<Vec<HubRequest>>,
    sockets: RefCell<VecDeque<Result<HubSocket, PlatformError>>>,
    socket_urls: RefCell<Vec<String>>,
    /// Keeps each scripted socket's sender alive, so an unscripted close is not an EOF.
    kept: RefCell<Vec<HubSocket>>,
}

#[derive(Clone, Default)]
pub struct FakeHub(Rc<HubState>);

impl FakeHub {
    /// The next screenshot answer.
    pub fn push_still(&self, reply: HubReply) {
        self.0.stills.borrow_mut().push_back(reply);
    }
    /// The next answer to a request whose URL contains `fragment` (a fold read, say).
    pub fn push_for(&self, fragment: &str, reply: HubReply) {
        let mut routed = self.0.routed.borrow_mut();
        match routed.iter_mut().find(|(known, _)| known == fragment) {
            Some((_, queue)) => queue.push_back(reply),
            None => routed.push((fragment.into(), VecDeque::from([reply]))),
        }
    }
    /// The next input socket the client opens.
    pub fn push_socket(&self, socket: HubSocket) {
        self.0.kept.borrow_mut().push(socket.clone());
        self.0.sockets.borrow_mut().push_back(Ok(socket));
    }
    /// The next socket attempt fails before it opens.
    pub fn push_socket_error(&self, error: PlatformError) {
        self.0.sockets.borrow_mut().push_back(Err(error));
    }
    pub fn requests(&self) -> Vec<HubRequest> {
        self.0.requests.borrow().clone()
    }
    pub fn socket_urls(&self) -> Vec<String> {
        self.0.socket_urls.borrow().clone()
    }
    pub fn screenshot_requests(&self) -> usize {
        self.0
            .requests
            .borrow()
            .iter()
            .filter(|request| request.url.contains("/api/screenshot"))
            .count()
    }
}

struct SocketShared {
    sent: RefCell<Vec<Frame>>,
    closed_by_client: RefCell<bool>,
    close_info: RefCell<Option<SocketClose>>,
}

/// The test's end of a socket the hub hands the client.
#[derive(Clone)]
pub struct HubSocket {
    shared: Rc<SocketShared>,
    incoming: mpsc::UnboundedSender<Result<Frame, PlatformError>>,
    receiver: Rc<RefCell<Option<SocketReceiver>>>,
}

impl Default for HubSocket {
    fn default() -> Self {
        let (incoming, receiver) = mpsc::unbounded();
        Self {
            shared: Rc::new(SocketShared {
                sent: RefCell::default(),
                closed_by_client: RefCell::default(),
                close_info: RefCell::default(),
            }),
            incoming,
            receiver: Rc::new(RefCell::new(Some(receiver))),
        }
    }
}

impl HubSocket {
    pub fn push(&self, frame: Frame) {
        let _ = self.incoming.unbounded_send(Ok(frame));
    }
    /// serve-sim's helper admits the input socket: its ready message (`0x83`).
    pub fn admit(&self) {
        self.push(Frame::Binary(vec![0x83]));
    }
    /// The hub closes the socket with a close frame.
    pub fn close(&self, code: u16, reason: &str) {
        *self.shared.close_info.borrow_mut() = Some(SocketClose {
            code,
            reason: reason.into(),
        });
        self.incoming.close_channel();
    }
    pub fn sent(&self) -> Vec<Frame> {
        self.shared.sent.borrow().clone()
    }
    /// The text messages the client sent, parsed; a binary message is `null`.
    pub fn sent_json(&self) -> Vec<serde_json::Value> {
        self.sent()
            .iter()
            .map(|frame| match frame {
                Frame::Text(text) => serde_json::from_str(text).unwrap_or_default(),
                Frame::Binary(_) => serde_json::Value::Null,
            })
            .collect()
    }

    pub fn closed_by_client(&self) -> bool {
        *self.shared.closed_by_client.borrow()
    }
}

struct Wire {
    shared: Rc<SocketShared>,
    receiver: mpsc::UnboundedReceiver<Result<Frame, PlatformError>>,
    info: Option<SocketClose>,
}

impl WebSocket for Wire {
    fn close_info(&self) -> Option<&SocketClose> {
        self.info.as_ref()
    }
    fn send(&mut self, frame: Frame) -> HostFuture<'_, ()> {
        async move {
            if *self.shared.closed_by_client.borrow() {
                return Err(PlatformError::Closed);
            }
            self.shared.sent.borrow_mut().push(frame);
            Ok(())
        }
        .boxed_local()
    }
    fn receive(&mut self) -> HostFuture<'_, Option<Frame>> {
        async move {
            let next = self.receiver.next().await;
            if next.is_none() {
                self.info = self.shared.close_info.borrow().clone();
            }
            next.transpose()
        }
        .boxed_local()
    }
    fn close(&mut self) -> HostFuture<'_, ()> {
        async move {
            *self.shared.closed_by_client.borrow_mut() = true;
            Ok(())
        }
        .boxed_local()
    }
}

/// `FakePlatform` plus a device hub behind every HTTP and socket request.
#[derive(Clone, Default)]
pub struct HubPlatform {
    pub base: FakePlatform,
    pub hub: FakeHub,
}

impl Storage for HubPlatform {
    fn get(&self, area: StorageArea, key: StorageKey) -> HostFuture<'_, Option<Vec<u8>>> {
        self.base.get(area, key)
    }
    fn write(&self, area: StorageArea, writes: Vec<StorageWrite>) -> HostFuture<'_, ()> {
        self.base.write(area, writes)
    }
    fn list(&self, area: StorageArea, namespace: String) -> HostFuture<'_, Vec<StorageKey>> {
        self.base.list(area, namespace)
    }
    fn transaction(&self, transaction: StorageTransaction) -> HostFuture<'_, bool> {
        self.base.transaction(transaction)
    }
}

impl Platform for HubPlatform {
    fn now_epoch_ms(&self) -> u64 {
        self.base.now_epoch_ms()
    }
    fn monotonic_ms(&self) -> u64 {
        self.base.monotonic_ms()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, PlatformError> {
        self.base.random_bytes(length)
    }
    fn sleep(&self, milliseconds: u64) -> LocalBoxFuture<'_, ()> {
        self.base.sleep(milliseconds)
    }
    fn yield_to_host(&self) -> LocalBoxFuture<'_, ()> {
        self.base.yield_to_host()
    }
    fn events(&self) -> LocalBoxStream<'static, PlatformEvent> {
        self.base.events()
    }
    fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        self.hub.http(request)
    }
    fn websocket(&self, request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        self.hub.websocket(request)
    }
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        self.base.host(action)
    }
}

impl FakeHub {
    pub fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        async move {
            self.0.requests.borrow_mut().push(HubRequest {
                method: request.method.clone(),
                url: request.url.clone(),
                max_response_bytes: request.max_response_bytes,
                body: request.body.clone(),
                credentials: request.credentials,
            });
            let routed = self
                .0
                .routed
                .borrow_mut()
                .iter_mut()
                .find(|(fragment, queue)| {
                    request.url.contains(fragment.as_str()) && !queue.is_empty()
                })
                .and_then(|(_, queue)| queue.pop_front());
            let reply = if let Some(reply) = routed {
                reply
            } else if request.url.contains("/stream.mjpeg") {
                HubReply::Status(200)
            } else {
                self.0
                    .stills
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or(HubReply::Hang)
            };
            match reply {
                HubReply::Body(body) => {
                    if body.len() > request.max_response_bytes {
                        return Err(PlatformError::TooLarge);
                    }
                    Ok(HttpResponse {
                        status: 200,
                        headers: Default::default(),
                        body,
                    })
                }
                HubReply::Response(status, body) => Ok(HttpResponse {
                    status,
                    headers: Default::default(),
                    body,
                }),
                HubReply::Status(status) => Ok(HttpResponse {
                    status,
                    headers: Default::default(),
                    body: Vec::new(),
                }),
                HubReply::Fail(error) => Err(error),
                HubReply::Hang => futures::future::pending().await,
            }
        }
        .boxed_local()
    }
    pub fn websocket(&self, request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        async move {
            self.0.socket_urls.borrow_mut().push(request.url);
            let next = self
                .0
                .sockets
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(PlatformError::Network("unscripted socket".into())))?;
            let receiver = next
                .receiver
                .borrow_mut()
                .take()
                .ok_or(PlatformError::Closed)?;
            Ok(Box::new(Wire {
                shared: next.shared.clone(),
                receiver,
                info: None,
            }) as Box<dyn WebSocket>)
        }
        .boxed_local()
    }
}
