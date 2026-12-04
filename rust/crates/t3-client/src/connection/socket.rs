//! A retained local RPC driver over the host's cancel-safe WebSocket receive.
#[cfg(test)]
#[path = "socket_clock_tests.rs"]
mod clock_tests;
use super::{
    ConnectionFailure, ConnectionVia, FailureKind, SessionFactory, map_remote_environment_error,
};
use crate::{
    ClientError,
    authorization::{AuthorizedEnvironment, RemoteAuthorization},
    permissions::{EnvironmentHttpClient, SessionGrants},
    platform::{Platform, PlatformError, SocketRequest, SocketSendProgress, WebSocket},
    rpc::{RpcEndpoint, RpcMethod, SessionEndpoint, activity::RpcActivity},
};
use futures::{
    FutureExt, Sink, SinkExt, StreamExt,
    channel::{mpsc, oneshot},
    future::{Either, LocalBoxFuture, select},
};
use std::{cell::RefCell, pin::Pin, rc::Rc};
use t3_contracts::{base_schemas::EnvironmentId, server::ServerConfig};
use t3_rpc::Frame;

const CLOSE_TIMEOUT_MS: u64 = 5_000;

struct OutgoingFrame {
    frame: Frame,
    progress: SocketSendProgress,
}

type FrameSink = Pin<Box<dyn Sink<OutgoingFrame, Error = PlatformError>>>;

struct SessionScope {
    endpoint: SessionEndpoint,
    platform: Rc<dyn Platform>,
    close: RefCell<Option<oneshot::Sender<()>>>,
    driver: RefCell<Option<LocalBoxFuture<'static, ()>>>,
    config: RefCell<Option<Rc<ServerConfig>>>,
    authorization: RemoteAuthorization,
    identity: crate::environment::SessionIdentity,
    revision: Option<u64>,
}
impl Drop for SessionScope {
    fn drop(&mut self) {
        self.endpoint.invalidate();
    }
}

#[derive(Clone)]
pub struct PlatformSession {
    inner: Rc<SessionScope>,
}
impl PlatformSession {
    pub fn endpoint(&self) -> SessionEndpoint {
        self.inner.endpoint.clone()
    }
    pub fn config(&self) -> Option<Rc<ServerConfig>> {
        self.inner.config.borrow().clone()
    }
    pub fn to_server_clock(&self, client_ms: f64) -> f64 {
        self.inner.endpoint.to_server_clock(client_ms)
    }
    pub fn invalidate(&self) {
        self.inner.endpoint.invalidate();
    }
    /// Finish a user-initiated disconnect even if the RPC or frame pump is blocked.
    pub(crate) async fn close(&self) {
        if let Some(close) = self.inner.close.borrow_mut().take() {
            let _ = close.send(());
        }
        self.run().await;
    }

    pub async fn run(&self) {
        futures::future::poll_fn(|cx| {
            let mut driver = self.inner.driver.borrow_mut();
            if let Some(active) = driver.as_mut()
                && active.as_mut().poll(cx).is_pending()
            {
                return std::task::Poll::Pending;
            }
            driver.take();
            std::task::Poll::Ready(())
        })
        .await;
    }
    async fn initial_config(&self) -> Result<(), ClientError> {
        let operation = self
            .inner
            .endpoint
            .initial_config_with_clock(self.inner.platform.as_ref())
            .boxed_local();
        let driver = self.run().boxed_local();
        match select(operation, driver).await {
            Either::Left((config, _)) => {
                self.inner
                    .authorization
                    .validate_session_at(&self.inner.identity, self.inner.revision)
                    .await
                    .map_err(|error| ClientError::InvalidPayload(error.to_string()))?;
                self.inner.config.replace(Some(Rc::new(config?)));
                Ok(())
            }
            Either::Right(_) => Err(ClientError::Disconnected),
        }
    }
}
impl RpcEndpoint for PlatformSession {
    fn destination(&self) -> Option<EnvironmentId> {
        self.inner.endpoint.destination()
    }
    fn call<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, ClientError>> {
        self.inner.endpoint.call::<M>(input)
    }
    fn subscribe<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> futures::stream::LocalBoxStream<'static, Result<M::Output, ClientError>> {
        self.inner.endpoint.subscribe::<M>(input)
    }
    fn command<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, crate::rpc::RpcCallError>>
    where
        M::Output: 'static,
    {
        self.inner.endpoint.command::<M>(input)
    }
}

#[derive(Clone)]
pub struct PlatformSessionFactory {
    platform: Rc<dyn Platform>,
    authorization: RemoteAuthorization,
    frames: Option<mpsc::Sender<super::ConnectionEvent>>,
    activity: Option<(RpcActivity, String)>,
}
impl PlatformSessionFactory {
    pub fn new(platform: Rc<dyn Platform>, authorization: RemoteAuthorization) -> Self {
        Self {
            platform,
            authorization,
            frames: None,
            activity: None,
        }
    }
    pub(crate) fn with_frames(mut self, frames: mpsc::Sender<super::ConnectionEvent>) -> Self {
        self.frames = Some(frames);
        self
    }
    pub(crate) fn with_activity(mut self, activity: Option<(RpcActivity, String)>) -> Self {
        self.activity = activity;
        self
    }
}
impl SessionFactory for PlatformSessionFactory {
    type Session = PlatformSession;
    fn open<'a>(
        &'a self,
        prepared: &'a AuthorizedEnvironment,
    ) -> LocalBoxFuture<'a, Result<PlatformSession, ConnectionFailure>> {
        async move {
            let revision = self.authorization.session_revision(&prepared.session);
            let state = EnvironmentHttpClient::new(
                self.platform.clone(),
                prepared.clone(),
                self.authorization.dpop_signer(),
                Some(self.authorization.clone()),
                false,
            )
            .fetch_session_state(None)
            .await
            .map_err(|error| map_remote_environment_error(&error, ConnectionVia::Direct))?;
            let grants = SessionGrants::from(&state);
            if !grants.valid {
                return Err(ConnectionFailure::new(
                    FailureKind::Authentication,
                    "The server did not authenticate this connection.",
                ));
            }
            self.authorization
                .validate_session_at(&prepared.session, revision)
                .await
                .map_err(|error| map_remote_environment_error(&error, ConnectionVia::Direct))?;
            let mut socket = self
                .platform
                .websocket(SocketRequest {
                    url: prepared.socket_url.expose().clone(),
                    protocols: Vec::new(),
                })
                .await
                .map_err(super::map_connection_platform_error)?;
            self.authorization
                .validate_session_at(&prepared.session, revision)
                .await
                .map_err(|error| map_remote_environment_error(&error, ConnectionVia::Direct))?;
            let (outgoing, outgoing_rx) = mpsc::channel(16);
            let (incoming_tx, incoming) = mpsc::channel(8);
            let sink: FrameSink = Box::pin(outgoing.sink_map_err(|_| PlatformError::Closed));
            let (endpoint, rpc) = crate::rpc::session_with_frame_mapper(
                sink,
                incoming,
                prepared.session.environment.clone(),
                grants,
                self.platform.monotonic_ms(),
                |frame, progress| OutgoingFrame { frame, progress },
            );
            let rpc = match &self.activity {
                Some((activity, label)) => rpc.observe(
                    activity.clone(),
                    self.platform.clone(),
                    prepared.session.environment.clone(),
                    label.clone(),
                ),
                None => rpc,
            };
            let ticks = futures::stream::unfold(self.platform.clone(), |platform| async move {
                platform.sleep(1_000).await;
                Some((platform.monotonic_ms(), platform))
            })
            .boxed_local();
            let clock = self.platform.clone();
            let frames = self.frames.clone();
            let generation = prepared.session.generation;
            let expiration = match &prepared.authorization {
                crate::authorization::HttpAuthorization::Dpop {
                    expires_at_epoch_ms,
                    ..
                } => Some(*expires_at_epoch_ms),
                _ => None,
            };
            let authorization = self.authorization.clone();
            let identity = prepared.session.clone();
            let (close, close_requested) = oneshot::channel();
            let closing_clock = self.platform.clone();
            let driver = async move {
                let requested = {
                    let socket = &mut *socket;
                    let transport = async move {
                        // Transport failures let the supervisor retry without waiting
                        // for a close handshake, once the RPC driver drains received frames.
                        let io = select(
                            rpc.run(ticks, move || clock.monotonic_ms()).boxed_local(),
                            pump(socket, outgoing_rx, incoming_tx, frames, generation)
                                .boxed_local(),
                        )
                        .map(|_| ())
                        .boxed_local();
                        if let Some(expiration) = expiration {
                            let renew = async move {
                                if authorization
                                    .renew_dpop_before_expiry(&identity, expiration)
                                    .await
                                    .is_ok()
                                {
                                    futures::future::pending::<()>().await;
                                }
                            }
                            .boxed_local();
                            let _ = select(io, renew).await;
                        } else {
                            io.await;
                        }
                    }
                    .boxed_local();
                    matches!(
                        select(close_requested, transport).await,
                        Either::Left((Ok(()), _)),
                    )
                };
                if requested {
                    let _ = select(socket.close(), closing_clock.sleep(CLOSE_TIMEOUT_MS)).await;
                }
            }
            .boxed_local();
            Ok(PlatformSession {
                inner: Rc::new(SessionScope {
                    endpoint,
                    close: RefCell::new(Some(close)),
                    platform: self.platform.clone(),
                    driver: RefCell::new(Some(driver)),
                    config: RefCell::new(None),
                    authorization: self.authorization.clone(),
                    identity: prepared.session.clone(),
                    revision,
                }),
            })
        }
        .boxed_local()
    }
    fn ready<'a>(
        &'a self,
        session: &'a PlatformSession,
    ) -> LocalBoxFuture<'a, Result<(), ConnectionFailure>> {
        async move {
            session
                .initial_config()
                .await
                .map_err(|error| super::runtime::session_failure(&error))
        }
        .boxed_local()
    }
    fn drive<'a>(&'a self, session: &'a PlatformSession) -> LocalBoxFuture<'a, ()> {
        session.run().boxed_local()
    }
}

async fn pump(
    socket: &mut dyn WebSocket,
    mut outgoing: mpsc::Receiver<OutgoingFrame>,
    mut incoming: mpsc::Sender<Result<Frame, PlatformError>>,
    mut frames: Option<mpsc::Sender<super::ConnectionEvent>>,
    generation: crate::types::Generation,
) {
    let mut pending = None;
    loop {
        enum Step {
            Send(Option<OutgoingFrame>),
            Receive(Result<Option<Frame>, PlatformError>),
            Deliver(Result<(), mpsc::SendError>),
        }
        let step = if pending.is_some() {
            let ready = futures::future::poll_fn(|cx| incoming.poll_ready_unpin(cx));
            match select(outgoing.next(), ready).await {
                Either::Left((frame, _)) => Step::Send(frame),
                Either::Right((result, _)) => Step::Deliver(result),
            }
        } else {
            // Hosts promise cancel-safe receive; a send always finishes before another receive.
            match select(outgoing.next(), socket.receive()).await {
                Either::Left((frame, _)) => Step::Send(frame),
                Either::Right((frame, _)) => Step::Receive(frame),
            }
        };
        match step {
            Step::Send(Some(OutgoingFrame { frame, progress })) => {
                if socket.send_with_progress(frame, progress).await.is_err() {
                    break;
                }
            }
            Step::Send(None) | Step::Receive(Ok(None) | Err(_)) | Step::Deliver(Err(_)) => break,
            Step::Receive(Ok(Some(frame))) => {
                if let Some(frames) = &mut frames {
                    let _ = frames.try_send(super::ConnectionEvent::Frame { generation });
                }
                pending = Some(Ok(frame));
            }
            Step::Deliver(Ok(())) => {
                if let Some(frame) = pending.take()
                    && incoming.start_send_unpin(frame).is_err()
                {
                    break;
                }
            }
        }
    }
    // A reply can be in the incoming queue when the socket closes. Give the RPC driver
    // its remaining frames and EOF, and discard any outgoing frames it produces on the way.
    drop(incoming);
    while outgoing.next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::HostFuture;

    struct Socket {
        receive: mpsc::UnboundedReceiver<Frame>,
        sent: Rc<RefCell<Vec<Frame>>>,
    }
    impl WebSocket for Socket {
        fn send(&mut self, frame: Frame) -> HostFuture<'_, ()> {
            async move {
                self.sent.borrow_mut().push(frame);
                Ok(())
            }
            .boxed_local()
        }
        fn receive(&mut self) -> HostFuture<'_, Option<Frame>> {
            async move { Ok(self.receive.next().await) }.boxed_local()
        }
        fn close(&mut self) -> HostFuture<'_, ()> {
            async { Ok(()) }.boxed_local()
        }
    }

    #[test]
    fn sends_and_outgoing_shutdown_progress_while_incoming_is_backpressured() {
        let (receive, receive_rx) = mpsc::unbounded();
        for index in 0..8 {
            assert!(
                receive
                    .unbounded_send(Frame::Text(index.to_string()))
                    .is_ok()
            );
        }
        let sent = Rc::new(RefCell::new(Vec::new()));
        let mut socket = Socket {
            receive: receive_rx,
            sent: sent.clone(),
        };
        let (mut outgoing, outgoing_rx) = mpsc::channel(1);
        let (incoming, mut incoming_rx) = mpsc::channel(0);
        let mut driver = Box::pin(pump(
            &mut socket,
            outgoing_rx,
            incoming,
            None,
            crate::types::Generation(1),
        ));
        assert!(driver.as_mut().now_or_never().is_none());
        assert!(
            outgoing
                .try_send(OutgoingFrame {
                    frame: Frame::Text("request".into()),
                    progress: SocketSendProgress::default(),
                })
                .is_ok()
        );
        assert!(driver.as_mut().now_or_never().is_none());
        assert_eq!(*sent.borrow(), vec![Frame::Text("request".into())]);
        assert!(
            matches!(incoming_rx.next().now_or_never(), Some(Some(Ok(Frame::Text(value)))) if value == "0")
        );
        drop(outgoing);
        assert!(driver.as_mut().now_or_never().is_some());
    }
}
