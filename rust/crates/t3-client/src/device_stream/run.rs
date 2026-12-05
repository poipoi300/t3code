//! The device mirror's driver: one task for the picture, one for the input socket.
//!
//! Port of `createDeviceStreamClient` (`packages/client-runtime/src/device/stream.ts`) for hosts
//! that have neither WebCodecs nor a streaming HTTP body. The picture is the hub's screenshot
//! endpoint, polled one request at a time (so a slow hub is back-pressure, never a queue). Input
//! goes over the same socket the browser opens (`/helper/ws` for serve-sim, `/ws?video=0` for
//! serve-emu), speaking the same messages.

use super::frame::{DeviceImage, MAX_CONTROL_BYTES, MAX_FRAME_BYTES, validate_image};
use crate::{
    device::{
        DeviceSession, DeviceTarget, DuoCommand, DuoControl, DuoRequest, Orientation, ScreenConfig,
        StreamStatus, android_key_packet, android_text_chunks, ios_key_packet, raw_point,
        tagged_json,
    },
    platform::{
        Credentials, HttpRequest, Platform, PlatformError, SocketClose, SocketRequest, WebSocket,
    },
};
use futures::{
    FutureExt, Stream, StreamExt,
    channel::mpsc,
    future::{Either, select},
};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use t3_contracts::device::DevicePlatform;
use t3_rpc::Frame;

const RETRY_DELAY_MS: u64 = 1_000;
/// Input reconnects start at [`RETRY_DELAY_MS`], TypeScript's `scheduleRetry` delay (which it never
/// grows), and double after each failure up to this.
const INPUT_RETRY_MAX_MS: u64 = 8_000;
/// How long an admitted input socket must stay up for its close to start the backoff over: a hub
/// that accepts the socket and drops it at once is still failing.
const INPUT_STABLE_MS: u64 = 5_000;
/// `FIRST_FRAME_TIMEOUT_MS`: how long the stream may go without a frame once it is connecting,
/// and how long one screenshot may take before the feed counts as stalled (the AVCC read timer).
const FIRST_FRAME_TIMEOUT_MS: u64 = 15_000;
const NO_VIDEO: &str = "No video received from the device. Reconnect to try again.";
const STALLED: &str = "Device stream stopped receiving video. Reconnecting…";
const DECODE_FAILED: &str = "Could not display the device stream. Reconnect to try again.";
/// Between the end of one screenshot and the start of the next.
const POLL_DELAY_MS: u64 = 250;
const PRIME_TIMEOUT_MS: u64 = 2_000;
const SEND_DEADLINE_MS: u64 = 5_000;
/// Inputs waiting for the socket. A touch end, key up or button release keeps a reserve so a
/// drag that filled the queue still lets go.
const MAX_QUEUED_INPUTS: usize = 256;
const RELEASE_RESERVE: usize = 32;
/// The longest key name or code a keyboard event may carry.
const MAX_KEY_NAME: usize = 32;
/// The most text one input may carry; `sendText` chunks it to 64 × 300 bytes anyway. A longer
/// input is dropped whole, so callers cut a paste to this first ([`cut_text`]).
pub const MAX_TEXT_BYTES: usize = 64 * 300;

/// The longest prefix of `text` that fits [`MAX_TEXT_BYTES`], cut at a character boundary: what
/// `sendText`'s 64 chunks would send of it.
pub fn cut_text(mut text: String) -> String {
    if text.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

const IOS_MSG_TOUCH: u8 = 0x03;
const IOS_MSG_BUTTON: u8 = 0x04;
const IOS_MSG_ORIENTATION: u8 = 0x07;
const IOS_MSG_DUO: u8 = 0x10;
const IOS_TAG_DUO_REPLY: u8 = 0x90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Begin,
    Move,
    End,
}

impl TouchPhase {
    fn name(self) -> &'static str {
        match self {
            Self::Begin => "begin",
            Self::Move => "move",
            Self::End => "end",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareButton {
    Home,
    Back,
    Recents,
    Power,
    AppSwitcher,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeviceInput {
    /// Normalized 0..1 coordinates in the displayed frame.
    Touch {
        phase: TouchPhase,
        x: f64,
        y: f64,
    },
    /// iOS only: coordinates already in the raw framebuffer.
    RawTouch {
        phase: TouchPhase,
        x: f64,
        y: f64,
    },
    Key {
        key: String,
        code: String,
        down: bool,
        ctrl: bool,
        meta: bool,
    },
    /// Android only: iOS input is HID key codes, which cannot carry arbitrary text.
    Text(String),
    Button(HardwareButton),
    Rotate,
    SetOrientation(Orientation),
    Duo(DuoCommand),
}

impl DeviceInput {
    /// Whether the input is well formed. A bad one is dropped, never sent.
    fn valid(&self) -> bool {
        match self {
            Self::Touch { x, y, .. } | Self::RawTouch { x, y, .. } => {
                x.is_finite() && y.is_finite()
            }
            Self::Key { key, code, .. } => key.len() <= MAX_KEY_NAME && code.len() <= MAX_KEY_NAME,
            Self::Text(text) => text.len() <= MAX_TEXT_BYTES,
            _ => true,
        }
    }

    /// Releases keep a reserve in the queue.
    fn releases(&self) -> bool {
        matches!(
            self,
            Self::Touch {
                phase: TouchPhase::End,
                ..
            } | Self::RawTouch {
                phase: TouchPhase::End,
                ..
            } | Self::Key { down: false, .. }
        )
    }
}

/// The sending side of a stream's input queue.
#[derive(Clone)]
pub struct InputSender(mpsc::UnboundedSender<DeviceInput>);

/// The queue [`DeviceStream::run`] reads. Dropping every sender ends the stream.
pub fn input_channel() -> (InputSender, mpsc::UnboundedReceiver<DeviceInput>) {
    let (sender, receiver) = mpsc::unbounded();
    (InputSender(sender), receiver)
}

impl InputSender {
    /// `false` when the queue is full (a release still fits in the reserve) or the stream ended.
    pub fn send(&self, input: DeviceInput) -> bool {
        let limit = if input.releases() {
            MAX_QUEUED_INPUTS
        } else {
            MAX_QUEUED_INPUTS - RELEASE_RESERVE
        };
        self.0.len() < limit && self.0.unbounded_send(input).is_ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputState {
    pub connected: bool,
    /// An input socket of this run stayed up and usable for [`INPUT_STABLE_MS`]: the hub lets
    /// this connection operate. A socket that opens and is closed at once (a refusal by close
    /// code, say) is connected for a moment but never lasts.
    pub lasted: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DuoState {
    pub pending: bool,
    pub requested: Option<DuoCommand>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamState {
    pub status: StreamStatus,
    /// Why the stream is connecting again, or what failed.
    pub detail: Option<String>,
    /// A frame arrived during this session, so a reconnect can keep showing it.
    pub has_frame: bool,
    pub screen: Option<ScreenConfig>,
    pub input: InputState,
    pub duo: DuoState,
    pub frame: Option<DeviceImage>,
    /// Counts frames shown, so a view repaints even when two frames have the same size.
    pub sequence: u64,
}

/// How [`DeviceStream::run`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    /// The input queue closed: the view went away.
    Stopped,
    Failed(String),
    /// The hub refused the ticket; mint a new one and run again.
    Unauthorized,
    /// The hub refused the input socket by name (an HTTP 401 or 403 upgrade, or a 1008 or 4401
    /// close). A new ticket fixes an expired one but not a connection that may only watch.
    InputRefused,
}

type Notify = Rc<dyn Fn(&StreamState)>;

struct Shared {
    session: DeviceSession,
    duo: DuoControl,
    detail: Option<String>,
    input_detail: Option<String>,
    frame: Option<DeviceImage>,
    has_frame: bool,
    sequence: u64,
    /// `frameTimer`: armed whenever the stream is connecting, cleared by a frame. Reaching it
    /// fails the stream.
    frame_deadline: Option<u64>,
    rotation_cursor: Option<Orientation>,
    pending_orientation: Option<u64>,
    /// When the current input socket opened; `None` while none is open.
    input_opened_at: Option<u64>,
    /// An input socket of this run lasted (see [`InputState::lasted`]).
    input_lasted: bool,
}

impl Shared {
    /// The open input socket has been up and usable for [`INPUT_STABLE_MS`].
    fn input_lasting(&self, now: u64, avcc: bool) -> bool {
        self.input_opened_at
            .is_some_and(|at| now.saturating_sub(at) >= INPUT_STABLE_MS)
            && self.session.can_input(avcc)
    }
}

struct Core<P> {
    platform: P,
    target: DeviceTarget,
    shared: RefCell<Shared>,
    notify: Notify,
    decode_failure: DecodeFailure,
}

/// Signals [`DeviceStream::run`] that the renderer could not decode a presented frame.
#[derive(Clone, Default)]
pub struct DecodeFailure(Rc<RefCell<DecodeFailureState>>);

#[derive(Default)]
struct DecodeFailureState {
    failed: bool,
    waker: Option<std::task::Waker>,
}

impl DecodeFailure {
    /// Marks the stream failed so [`DeviceStream::run`] closes its socket and stops polling.
    pub fn fail(&self) {
        let mut state = self.0.borrow_mut();
        if !state.failed {
            state.failed = true;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }
    }

    fn is_failed(&self) -> bool {
        self.0.borrow().failed
    }

    async fn wait(&self) {
        futures::future::poll_fn(|cx| {
            let mut state = self.0.borrow_mut();
            if state.failed {
                std::task::Poll::Ready(())
            } else {
                state.waker = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        })
        .await
    }
}

pub struct DeviceStream<P: Platform + Clone + 'static> {
    platform: P,
    target: DeviceTarget,
    decode_failure: DecodeFailure,
}

impl<P: Platform + Clone + 'static> DeviceStream<P> {
    pub fn new(platform: P, target: DeviceTarget) -> Self {
        Self {
            platform,
            target,
            decode_failure: DecodeFailure::default(),
        }
    }

    /// A handle the view calls if the platform image decoder rejects a frame.
    pub fn decode_failure(&self) -> DecodeFailure {
        self.decode_failure.clone()
    }

    /// Streams until the view goes away, the hub refuses the ticket, or a frame breaks the
    /// bounds. The caller shows each state and, on [`StreamEnd::Unauthorized`], renews access.
    pub async fn run(
        self,
        inputs: impl Stream<Item = DeviceInput> + Unpin,
        on_state: impl Fn(&StreamState) + 'static,
    ) -> StreamEnd {
        let now = self.platform.monotonic_ms();
        let mut session = DeviceSession::default();
        session.start(now);
        let core = Rc::new(Core {
            platform: self.platform,
            target: self.target,
            shared: RefCell::new(Shared {
                session,
                duo: DuoControl::default(),
                detail: None,
                input_detail: None,
                frame: None,
                has_frame: false,
                sequence: 0,
                frame_deadline: Some(now.saturating_add(FIRST_FRAME_TIMEOUT_MS)),
                rotation_cursor: None,
                pending_orientation: None,
                input_opened_at: None,
                input_lasted: false,
            }),
            notify: Rc::new(on_state),
            decode_failure: self.decode_failure,
        });
        core.emit();
        let video = core.clone().video_loop();
        let input = core.clone().input_loop(inputs);
        let ended = match select(Box::pin(video), Box::pin(input)).await {
            Either::Left((end, _)) | Either::Right((end, _)) => end,
        };
        core.shared.borrow_mut().session.stop();
        match &ended {
            StreamEnd::Stopped => {}
            StreamEnd::Failed(message) => {
                core.shared.borrow_mut().session.fail(message.clone());
            }
            StreamEnd::Unauthorized | StreamEnd::InputRefused => {
                core.shared.borrow_mut().session.status = StreamStatus::Unauthorized;
            }
        }
        core.emit();
        ended
    }
}

impl<P: Platform + Clone + 'static> Core<P> {
    fn now(&self) -> u64 {
        self.platform.monotonic_ms()
    }

    fn avcc(&self) -> bool {
        self.target.avcc()
    }

    fn emit(&self) {
        let now = self.now();
        let state = {
            let shared = self.shared.borrow();
            StreamState {
                status: shared.session.status.clone(),
                detail: match &shared.session.status {
                    StreamStatus::Failed(message) => Some(message.clone()),
                    _ => shared.detail.clone(),
                },
                has_frame: shared.has_frame,
                screen: shared.session.screen.clone(),
                input: InputState {
                    connected: shared.session.can_input(self.avcc()),
                    lasted: shared.input_lasted || shared.input_lasting(now, self.avcc()),
                    detail: shared.input_detail.clone(),
                },
                duo: DuoState {
                    pending: shared.duo.active.is_some(),
                    requested: shared.duo.requested().cloned(),
                    error: shared.duo.error.clone(),
                },
                frame: shared.frame.clone(),
                sequence: shared.sequence,
            }
        };
        (self.notify)(&state);
    }

    fn running(&self) -> bool {
        matches!(
            self.shared.borrow().session.status,
            StreamStatus::Connecting | StreamStatus::Streaming
        )
    }

    fn credentials(&self) -> Credentials {
        if self.target.access.credentials {
            Credentials::Include
        } else {
            Credentials::Omit
        }
    }

    fn request(&self, method: &str, url: String, cap: usize) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            url,
            headers: BTreeMap::new(),
            body: Vec::new(),
            credentials: self.credentials(),
            max_response_bytes: cap,
        }
    }

    /// Marks the stream failed; the loops end on their next turn.
    fn fail(&self, message: &str) -> StreamEnd {
        StreamEnd::Failed(message.to_owned())
    }

    /// TypeScript's `connecting`: back to connecting, with the no-video deadline armed unless it
    /// already is.
    fn connecting(&self, detail: Option<String>) {
        let now = self.now();
        {
            let mut shared = self.shared.borrow_mut();
            shared
                .frame_deadline
                .get_or_insert(now.saturating_add(FIRST_FRAME_TIMEOUT_MS));
            if shared.session.status == StreamStatus::Streaming {
                shared.session.status = StreamStatus::Connecting;
            }
            shared.detail = detail;
        }
        self.emit();
    }

    // ---- picture ----------------------------------------------------------------------------

    async fn video_loop(self: Rc<Self>) -> StreamEnd {
        let url = self.target.screenshot_url();
        loop {
            if !self.running() {
                return StreamEnd::Stopped;
            }
            let token = self.shared.borrow().session.token();
            let deadline = self.shared.borrow().frame_deadline;
            let now = self.now();
            if deadline.is_some_and(|at| now >= at) {
                return self.fail(NO_VIDEO);
            }
            // One screenshot may take as long as the AVCC read timer, and never past the deadline
            // (which is at most that far away).
            let limit = deadline.map_or(FIRST_FRAME_TIMEOUT_MS, |at| at - now);
            let fetch = self
                .platform
                .http(self.request("POST", url.clone(), MAX_FRAME_BYTES));
            let outcome = match select(fetch, Box::pin(self.platform.sleep(limit))).await {
                Either::Left((result, _)) => Some(result),
                Either::Right(_) => None,
            };
            let now = self.now();
            let Some(result) = outcome else {
                if deadline.is_some_and(|at| now >= at) {
                    return self.fail(NO_VIDEO);
                }
                self.connecting(Some(STALLED.into()));
                self.platform.sleep(RETRY_DELAY_MS).await;
                continue;
            };
            let response = match result {
                Ok(response) => response,
                Err(PlatformError::TooLarge) => {
                    return self.fail(
                        "The device sent a frame that is too large. Reconnect to try again.",
                    );
                }
                Err(_) => {
                    self.connecting(Some("Could not receive the device stream.".into()));
                    self.platform.sleep(RETRY_DELAY_MS).await;
                    continue;
                }
            };
            if matches!(response.status, 401 | 403) {
                return StreamEnd::Unauthorized;
            }
            if !(200..300).contains(&response.status) {
                self.connecting(Some(format!("stream {}", response.status)));
                self.platform.sleep(RETRY_DELAY_MS).await;
                continue;
            }
            let image = match validate_image(response.body) {
                Ok(image) => image,
                Err(_) => {
                    return self.fail("The device sent a frame that could not be displayed. Reconnect to try again.");
                }
            };
            {
                let mut shared = self.shared.borrow_mut();
                if !shared.session.frame_presented(token, now, true, true) {
                    return StreamEnd::Stopped;
                }
                shared.has_frame = true;
                shared.frame_deadline = None;
                shared.detail = None;
                if !self.avcc() {
                    // Without a screen-config channel the frame is the screen.
                    let (width, height) = (f64::from(image.width), f64::from(image.height));
                    if shared
                        .session
                        .screen
                        .as_ref()
                        .is_none_or(|screen| screen.width != width || screen.height != height)
                    {
                        shared.session.screen = Some(android_screen(width, height));
                    }
                }
                if shared
                    .frame
                    .as_ref()
                    .is_none_or(|last| last.bytes != image.bytes)
                {
                    shared.sequence += 1;
                    shared.frame = Some(image);
                }
            }
            self.emit();
            self.platform.sleep(POLL_DELAY_MS).await;
        }
    }

    // ---- input ------------------------------------------------------------------------------

    async fn input_loop(
        self: Rc<Self>,
        mut inputs: impl Stream<Item = DeviceInput> + Unpin,
    ) -> StreamEnd {
        if self.target.video_only {
            // A read-only connection watches; the hub would refuse its input socket.
            let wait_inputs = async { while inputs.next().await.is_some() {} };
            return match select(Box::pin(wait_inputs), Box::pin(self.decode_failure.wait())).await {
                Either::Left(_) => StreamEnd::Stopped,
                Either::Right(_) => self.fail(DECODE_FAILED),
            };
        }
        let mut backoff = InputBackoff::default();
        loop {
            if !self.running() {
                return StreamEnd::Stopped;
            }
            if self.decode_failure.is_failed() {
                return self.fail(DECODE_FAILED);
            }
            let token = self.shared.borrow_mut().session.replace_input();
            self.shared.borrow_mut().input_detail = None;
            self.emit();
            if self.avcc() && !self.target.serve_sim_only {
                match select(Box::pin(self.prime()), Box::pin(self.decode_failure.wait())).await {
                    Either::Left((true, _)) => return StreamEnd::Unauthorized,
                    Either::Left((false, _)) => {}
                    Either::Right(_) => return self.fail(DECODE_FAILED),
                }
            }
            if !self.running() {
                return StreamEnd::Stopped;
            }
            let opened = match select(
                self.platform.websocket(SocketRequest {
                    url: self.target.input_url(true),
                    protocols: Vec::new(),
                }),
                Box::pin(self.decode_failure.wait()),
            )
            .await
            {
                Either::Left((opened, _)) => opened,
                Either::Right(((), opening)) => {
                    if let Some(Ok(mut socket)) = opening.now_or_never() {
                        let _ = socket.close().await;
                    }
                    return self.fail(DECODE_FAILED);
                }
            };
            let (close, detail) = match opened {
                Ok(mut socket) => {
                    self.shared.borrow_mut().input_opened_at = Some(self.now());
                    drain(&mut inputs);
                    if !self.avcc() {
                        let mut shared = self.shared.borrow_mut();
                        shared.session.input_opened(token, false);
                    }
                    self.emit();
                    match self.pump(&mut *socket, token, &mut inputs).await {
                        Pump::Ended => {
                            let _ = socket.close().await;
                            return StreamEnd::Stopped;
                        }
                        Pump::DecodeFailed => {
                            let _ = socket.close().await;
                            return self.fail(DECODE_FAILED);
                        }
                        Pump::Closed(close) => {
                            let detail = close.reason.clone();
                            (close, detail)
                        }
                        Pump::Violation(detail) => {
                            let _ = socket.close().await;
                            (
                                SocketClose {
                                    code: 1009,
                                    reason: String::new(),
                                },
                                detail,
                            )
                        }
                    }
                }
                Err(PlatformError::SocketHandshakeClosed { close, http_status }) => {
                    let code = match http_status {
                        Some(401 | 403) => 1008,
                        _ => close.code,
                    };
                    let detail = close.reason.clone();
                    (
                        SocketClose {
                            code,
                            reason: close.reason,
                        },
                        detail,
                    )
                }
                Err(_) => (SocketClose::ABNORMAL, String::new()),
            };
            // TypeScript reads an abnormal close (1006) under a ticket as a refused ticket, because
            // a browser hides the upgrade's status, and so restarts the picture with the input.
            // Here every screenshot carries the same ticket through the hub's same check and
            // reports a refusal by its status, and a refused upgrade whose status the platform
            // sees arrives as 1008. An abnormal close is then a down input socket: input
            // reconnects and the picture streams on.
            // Judged before the close takes the admission away. A refusal by close code ends the
            // run, but one that came after a lasting socket still reports that it lasted.
            let stable = {
                let mut shared = self.shared.borrow_mut();
                let stable = shared.input_lasting(self.now(), self.avcc());
                shared.input_opened_at = None;
                shared.input_lasted |= stable;
                stable
            };
            let retry = self.shared.borrow_mut().session.input_closed(
                token,
                close.code,
                false,
                &close.reason,
            );
            self.shared.borrow_mut().duo.clear(None);
            self.shared.borrow_mut().rotation_cursor = None;
            self.shared.borrow_mut().input_detail = Some(if !detail.is_empty() {
                detail
            } else if close.code == 1006 {
                "input socket refused".into()
            } else {
                format!("closed {}", close.code)
            });
            self.emit();
            if !retry {
                return match self.shared.borrow().session.status.clone() {
                    StreamStatus::Unauthorized => StreamEnd::InputRefused,
                    StreamStatus::Failed(message) => StreamEnd::Failed(message),
                    _ => StreamEnd::Stopped,
                };
            }
            if stable {
                backoff.reset();
            }
            // Without randomness every mirror waits the nominal delay.
            let random = self
                .platform
                .random_bytes(1)
                .ok()
                .and_then(|bytes| bytes.first().copied())
                .unwrap_or(0);
            // Inputs sent while the socket is down are dropped, as the browser's `send` does.
            let wait = Box::pin(self.platform.sleep(backoff.next(random)));
            match wait_discarding(&mut inputs, wait, &self.decode_failure).await {
                WaitOutcome::Ready => {}
                WaitOutcome::Stopped => return StreamEnd::Stopped,
                WaitOutcome::DecodeFailed => return self.fail(DECODE_FAILED),
            }
        }
    }

    /// serve-sim's helper pushes its screen config once capture runs; touching the MJPEG endpoint
    /// starts it. One aborted request is enough. `true` when the hub refused the ticket.
    async fn prime(&self) -> bool {
        let request = self.request("GET", self.target.video_url(true), 1024);
        match select(
            self.platform.http(request),
            Box::pin(self.platform.sleep(PRIME_TIMEOUT_MS)),
        )
        .await
        {
            Either::Left((Ok(response), _)) => matches!(response.status, 401 | 403),
            _ => false,
        }
    }

    async fn pump(
        &self,
        socket: &mut dyn WebSocket,
        token: crate::device::InputToken,
        inputs: &mut (impl Stream<Item = DeviceInput> + Unpin),
    ) -> Pump {
        loop {
            let duo_wait = match self.shared.borrow().duo.active.as_ref() {
                Some(active) => Either::Left(
                    self.platform
                        .sleep(active.deadline.saturating_sub(self.now())),
                ),
                None => Either::Right(futures::future::pending::<()>()),
            };
            enum Event {
                Frame(Result<Option<Frame>, PlatformError>),
                Input(Option<DeviceInput>),
                DuoDeadline,
                DecodeFailed,
            }
            let event = {
                let receive = socket.receive();
                let decode_failed = self.decode_failure.wait();
                futures::pin_mut!(receive, duo_wait, decode_failed);
                let next = inputs.next();
                futures::pin_mut!(next);
                match select(select(receive, next), select(duo_wait, decode_failed)).await {
                    Either::Left((Either::Left((frame, _)), _)) => Event::Frame(frame),
                    Either::Left((Either::Right((input, _)), _)) => Event::Input(input),
                    Either::Right((Either::Left((_, _)), _)) => Event::DuoDeadline,
                    Either::Right((Either::Right(((), _)), _)) => Event::DecodeFailed,
                }
            };
            match event {
                Event::DecodeFailed => return Pump::DecodeFailed,
                Event::Frame(Ok(Some(Frame::Binary(bytes)))) => {
                    if bytes.len() > MAX_CONTROL_BYTES {
                        return Pump::Violation("Device input message was too large.".into());
                    }
                    if let Some(sends) = self.inbound(token, &bytes) {
                        for message in sends {
                            if !self.send(socket, message).await {
                                return Pump::Violation("input socket stalled".into());
                            }
                        }
                    }
                }
                Event::Frame(Ok(Some(Frame::Text(text)))) => {
                    if text.len() > MAX_CONTROL_BYTES {
                        return Pump::Violation("Device input message was too large.".into());
                    }
                }
                Event::Frame(Ok(None)) | Event::Frame(Err(_)) => {
                    return Pump::Closed(
                        socket
                            .close_info()
                            .cloned()
                            .unwrap_or(SocketClose::ABNORMAL),
                    );
                }
                Event::Input(None) => return Pump::Ended,
                Event::Input(Some(input)) => {
                    if !input.valid() {
                        continue;
                    }
                    for message in self.encode(input) {
                        if !self.send(socket, message).await {
                            return Pump::Violation("input socket stalled".into());
                        }
                    }
                }
                Event::DuoDeadline => {
                    let now = self.now();
                    self.shared.borrow_mut().duo.tick(now);
                    self.emit();
                }
            }
        }
    }

    async fn send(&self, socket: &mut dyn WebSocket, message: Frame) -> bool {
        let sent = select(
            socket.send(message),
            Box::pin(self.platform.sleep(SEND_DEADLINE_MS)),
        )
        .await;
        matches!(sent, Either::Left((Ok(()), _)))
    }

    /// A message from the hub. Returns frames to send in answer, if any.
    fn inbound(&self, token: crate::device::InputToken, bytes: &[u8]) -> Option<Vec<Frame>> {
        if !self.avcc() {
            return None;
        }
        let mut answers = Vec::new();
        {
            let mut shared = self.shared.borrow_mut();
            let previous = shared.session.screen.clone();
            if bytes.first() == Some(&IOS_TAG_DUO_REPLY) {
                if let Some(reply) = control_reply(&bytes[1..]) {
                    let now = self.now();
                    if let Some(next) = shared.duo.receive(reply.0, reply.1, reply.2, now) {
                        answers.extend(self.duo_frame(&mut shared, next));
                    }
                }
            } else if shared.session.input_message(token, bytes)
                && bytes.first() == Some(&0x82)
                && let Some(screen) = shared.session.screen.clone()
            {
                if let Some(pose) = screen.hinge_pose
                    && previous.as_ref().and_then(|p| p.hinge_pose) != Some(pose)
                {
                    shared.rotation_cursor = Some(if pose == crate::device::DuoPose::Laptop {
                        Orientation::LandscapeLeft
                    } else {
                        Orientation::Portrait
                    });
                } else if previous.as_ref().map(|p| p.orientation) != Some(screen.orientation) {
                    shared.rotation_cursor = Some(screen.orientation);
                }
                if let Some(id) = shared.pending_orientation.take() {
                    let now = self.now();
                    if let Some(next) = shared.duo.receive(id, true, None, now) {
                        answers.extend(self.duo_frame(&mut shared, next));
                    }
                }
            }
        }
        self.emit();
        Some(answers)
    }

    /// The frame a Duo request travels in. Orientation goes as the plain orientation message; a
    /// control that cannot be sent clears the queue, as `createDuoControl` does.
    fn duo_frame(&self, shared: &mut Shared, request: DuoRequest) -> Option<Frame> {
        let screen = shared.session.screen.as_ref();
        let usable = shared.session.can_input(true)
            && screen.is_some_and(|screen| screen.supports_hinge_angle)
            && match &request.command {
                DuoCommand::Physical(_) => screen.is_some_and(|s| s.supports_physical_orientation),
                _ => true,
            };
        if !usable {
            shared.duo.clear(Some("Device is disconnected.".into()));
            return None;
        }
        shared.pending_orientation = None;
        let payload = match &request.command {
            DuoCommand::Orientation(orientation) => {
                shared.pending_orientation = Some(request.request_id);
                shared.rotation_cursor = Some(*orientation);
                tagged_json(IOS_MSG_ORIENTATION, json!({ "orientation": orientation }))
            }
            command => tagged_json(
                IOS_MSG_DUO,
                json!({ "requestId": request.request_id, "command": command }),
            ),
        };
        match payload {
            Ok(bytes) => Some(Frame::Binary(bytes)),
            Err(_) => {
                shared.duo.clear(Some("Device is disconnected.".into()));
                None
            }
        }
    }

    /// The messages one input becomes. Empty when the input does not apply or the socket cannot
    /// take input yet.
    fn encode(&self, input: DeviceInput) -> Vec<Frame> {
        let avcc = self.avcc();
        let platform = self.target.platform.clone();
        if let DeviceInput::Duo(command) = input {
            let mut shared = self.shared.borrow_mut();
            let now = self.now();
            let frame = shared
                .duo
                .enqueue(command, now)
                .and_then(|request| self.duo_frame(&mut shared, request));
            drop(shared);
            self.emit();
            return frame.into_iter().collect();
        }
        let (allowed, screen) = {
            let shared = self.shared.borrow();
            (
                shared.session.can_input(avcc),
                shared.session.screen.clone(),
            )
        };
        if !allowed {
            return Vec::new();
        }
        let json = |value: Value| Frame::Text(value.to_string());
        let binary = |tag: u8, value: Value| tagged_json(tag, value).ok().map(Frame::Binary);
        let messages: Vec<Option<Frame>> = match input {
            DeviceInput::Touch { phase, x, y } if avcc => {
                let point = raw_point(platform.clone(), screen.as_ref(), x, y);
                vec![binary(
                    IOS_MSG_TOUCH,
                    json!({"type": phase.name(), "x": point.x, "y": point.y}),
                )]
            }
            DeviceInput::Touch { phase, x, y } => {
                let action = match phase {
                    TouchPhase::Begin => "down",
                    TouchPhase::Move => "move",
                    TouchPhase::End => "up",
                };
                vec![Some(json(
                    json!({"type": "touch", "action": action, "x": x, "y": y}),
                ))]
            }
            DeviceInput::RawTouch { phase, x, y } => {
                if platform == DevicePlatform::Ios {
                    vec![binary(
                        IOS_MSG_TOUCH,
                        json!({"type": phase.name(), "x": x, "y": y}),
                    )]
                } else {
                    Vec::new()
                }
            }
            DeviceInput::Key {
                key,
                code,
                down,
                ctrl,
                meta,
            } => {
                if avcc {
                    vec![ios_key_packet(&code, down).map(Frame::Binary)]
                } else {
                    vec![android_key_packet(&key, down, ctrl, meta).map(json)]
                }
            }
            DeviceInput::Text(text) => {
                if avcc {
                    Vec::new()
                } else {
                    android_text_chunks(&text)
                        .into_iter()
                        .map(|chunk| Some(json(json!({"type": "text", "text": chunk}))))
                        .collect()
                }
            }
            DeviceInput::Button(button) => self.encode_button(button, avcc, platform.clone()),
            DeviceInput::Rotate => {
                if platform != DevicePlatform::Ios {
                    Vec::new()
                } else {
                    self.rotate(screen.as_ref())
                }
            }
            DeviceInput::SetOrientation(orientation) => {
                if platform == DevicePlatform::Ios {
                    vec![binary(
                        IOS_MSG_ORIENTATION,
                        json!({"orientation": orientation}),
                    )]
                } else {
                    Vec::new()
                }
            }
            DeviceInput::Duo(_) => Vec::new(),
        };
        messages.into_iter().flatten().collect()
    }

    fn encode_button(
        &self,
        button: HardwareButton,
        avcc: bool,
        platform: DevicePlatform,
    ) -> Vec<Option<Frame>> {
        if avcc {
            let name = match button {
                HardwareButton::Home => Some("home"),
                HardwareButton::AppSwitcher | HardwareButton::Recents => Some("app_switcher"),
                HardwareButton::Power => Some("lock"),
                HardwareButton::Back if platform == DevicePlatform::Android => Some("back"),
                HardwareButton::Back => None,
            };
            return vec![
                name.and_then(|name| tagged_json(IOS_MSG_BUTTON, json!({"button": name})).ok())
                    .map(Frame::Binary),
            ];
        }
        let name = match button {
            HardwareButton::Home => "home",
            HardwareButton::Back => "back",
            HardwareButton::Recents | HardwareButton::AppSwitcher => "recents",
            HardwareButton::Power => "power",
        };
        vec![Some(Frame::Text(json!({"type": name}).to_string()))]
    }

    fn rotate(&self, screen: Option<&ScreenConfig>) -> Vec<Option<Frame>> {
        let mut shared = self.shared.borrow_mut();
        let hinge = screen.is_some_and(|screen| screen.supports_hinge_angle);
        let current = if hinge {
            shared
                .rotation_cursor
                .or(screen.map(|screen| screen.orientation))
        } else {
            screen.map(|screen| screen.orientation)
        }
        .unwrap_or(Orientation::Portrait);
        let next = current.next();
        if hinge {
            shared.rotation_cursor = Some(next);
            let now = self.now();
            let frame = shared
                .duo
                .enqueue(DuoCommand::Orientation(next), now)
                .and_then(|request| self.duo_frame(&mut shared, request));
            drop(shared);
            self.emit();
            vec![frame]
        } else {
            vec![
                tagged_json(IOS_MSG_ORIENTATION, json!({"orientation": next}))
                    .ok()
                    .map(Frame::Binary),
            ]
        }
    }
}

enum Pump {
    /// The input queue closed.
    Ended,
    /// The image decoder rejected a frame.
    DecodeFailed,
    Closed(SocketClose),
    /// The peer broke a bound; the socket is closed and reconnected.
    Violation(String),
}

/// Throws away whatever is already queued.
fn drain(inputs: &mut (impl Stream<Item = DeviceInput> + Unpin)) {
    while let Some(Some(_)) = inputs.next().now_or_never() {}
}

enum WaitOutcome {
    Ready,
    Stopped,
    DecodeFailed,
}

/// Waits for `wait`, dropping inputs meanwhile.
/// The waits between input socket attempts.
#[derive(Debug, Default)]
struct InputBackoff {
    failures: u32,
}

impl InputBackoff {
    /// The wait before the next attempt: [`RETRY_DELAY_MS`] doubled for each failure before it, up
    /// to [`INPUT_RETRY_MAX_MS`]. `random` takes up to a fifth off, so mirrors whose sockets
    /// dropped together spread out; the wait never passes the nominal delay.
    fn next(&mut self, random: u8) -> u64 {
        let nominal = RETRY_DELAY_MS
            .saturating_mul(1 << self.failures.min(8))
            .min(INPUT_RETRY_MAX_MS);
        self.failures = self.failures.saturating_add(1);
        nominal - nominal * u64::from(random) / (5 * 256)
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

async fn wait_discarding(
    inputs: &mut (impl Stream<Item = DeviceInput> + Unpin),
    mut wait: std::pin::Pin<Box<impl std::future::Future<Output = ()>>>,
    decode_failure: &DecodeFailure,
) -> WaitOutcome {
    loop {
        let decode_failed = decode_failure.wait();
        futures::pin_mut!(decode_failed);
        match select(select(&mut wait, inputs.next()), decode_failed).await {
            Either::Left((Either::Left(_), _)) => return WaitOutcome::Ready,
            Either::Left((Either::Right((Some(_), _)), _)) => {}
            Either::Left((Either::Right((None, _)), _)) => return WaitOutcome::Stopped,
            Either::Right(_) => return WaitOutcome::DecodeFailed,
        }
    }
}

fn android_screen(width: f64, height: f64) -> ScreenConfig {
    ScreenConfig {
        width,
        height,
        orientation: if width > height {
            Orientation::LandscapeLeft
        } else {
            Orientation::Portrait
        },
        input_unavailable: false,
        screen_id: None,
        supports_hinge_angle: false,
        supports_physical_orientation: false,
        hinge_angle: None,
        hinge_pose: None,
        table_mode: false,
        table_mode_available: false,
    }
}

/// `{requestId, ok, error?}` as the hub sends a Duo control reply.
fn control_reply(payload: &[u8]) -> Option<(u64, bool, Option<String>)> {
    let value: Value = serde_json::from_slice(payload).ok()?;
    let id = value.get("requestId")?.as_u64()?;
    let ok = value.get("ok")?.as_bool()?;
    let error = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((id, ok, error))
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
