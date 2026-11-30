//! Untrusted parsing in a child process that can be killed.
//!
//! A parser such as ttf-parser or SQLite cannot be interrupted from outside, and a check that
//! re-reads the format to predict its cost can always be made to disagree with the real parser.
//! So the parse runs in a helper process: the host ([`Worker`]) kills it at a wall-clock deadline,
//! when the worker is dropped (the viewer closed) and when it exceeds the reply bound, and the
//! helper ([`serve`]) limits its own address space. Only bytes cross: a request frame in, a reply
//! frame out. The TypeScript reference did the same with a web worker it terminated after 30 s.
//!
//! This is a resource boundary, not a sandbox: the helper has the app's privileges.
//!
//! Native only. A WebAssembly host has no processes.
//!
//! Frames, little endian. Request: `u32` deadline in milliseconds, `u32` length, payload. Reply:
//! `u32` length, payload. The helper first writes [`MAGIC`] so the host knows a helper answered
//! and not another program, whatever else the executable printed before.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    time::Duration,
};

use t3_process::{Environment, ProcessOptions, SpawnedProcess};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc as jobs, oneshot},
};

/// What a helper writes before its first reply.
pub const MAGIC: &[u8; 8] = b"T3ISOL01";
/// How long a helper has to say [`MAGIC`] after it starts.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// Output a helper may print before [`MAGIC`] (a test harness prints a banner).
const MAX_NOISE: usize = 64 * 1024;
/// Replies to a replayed [`Worker::set_prelude`] request are read up to this size and dropped.
const PRELUDE_REPLY: usize = 16 * 1024 * 1024;
/// A helper that outlives its deadline by this much ends itself.
const SELF_EXIT_SLACK: Duration = Duration::from_secs(5);
/// The largest request a helper reads.
const MAX_REQUEST: usize = 128 * 1024 * 1024;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// No helper could be started or none answered: run without isolation or refuse.
    #[error("the helper process is unavailable")]
    Unavailable,
    /// The deadline passed. The helper was killed and reaped before this was returned.
    #[error("the helper did not answer before the deadline")]
    Deadline,
    /// The reply was larger than the caller allows. The helper was killed.
    #[error("the helper's reply was too large")]
    TooLarge,
    /// The helper died (crashed, or killed for memory) or broke the framing.
    #[error("the helper process failed")]
    Failed,
}

/// How to start a helper: the executable and its arguments. The default is the running
/// executable with a flag its `main` recognises.
#[derive(Clone, Debug)]
pub struct Launcher {
    program: OsString,
    args: Vec<OsString>,
    env: Environment,
}

impl Launcher {
    pub fn new(
        program: impl Into<OsString>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: Environment::new(),
        }
    }

    /// The running executable, started with `args`.
    pub fn current_exe(args: impl IntoIterator<Item = impl Into<OsString>>) -> io::Result<Self> {
        Ok(Self::new(std::env::current_exe()?, args))
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.insert(key.into(), Some(value.into()));
        self
    }
}

/// A request: `head` then `body`, sent as one frame. Large bodies are shared, not copied.
#[derive(Clone, Debug, Default)]
pub struct Payload {
    pub head: Vec<u8>,
    pub body: Arc<Vec<u8>>,
}

impl Payload {
    pub fn new(head: Vec<u8>, body: Arc<Vec<u8>>) -> Self {
        Self { head, body }
    }
}

impl From<Vec<u8>> for Payload {
    fn from(head: Vec<u8>) -> Self {
        Self {
            head,
            body: Arc::default(),
        }
    }
}

struct Job {
    payload: Payload,
    deadline: Duration,
    max_reply: usize,
    reply: oneshot::Sender<Result<Vec<u8>, CallError>>,
}

enum Message {
    Call(Job),
    Prelude(Option<Payload>),
}

/// One helper process at a time, started on the first call and again after it dies or is killed.
/// Requests run one after another.
///
/// Dropping the worker kills the helper, whatever it is doing. Dropping one call's future does
/// not: a request not yet started is never sent, and one already running finishes within its
/// deadline, so what the helper holds (an opened file) survives a request nobody wants any more.
pub struct Worker {
    jobs: jobs::UnboundedSender<Message>,
    pid: Arc<AtomicU32>,
    /// Dropped with the worker, which is how the host thread learns to stop mid-request.
    _alive: oneshot::Sender<()>,
}

impl Worker {
    pub fn new(launcher: Launcher) -> Self {
        let (jobs, requests) = jobs::unbounded_channel();
        let (alive, gone) = oneshot::channel();
        let pid = Arc::new(AtomicU32::new(0));
        let host_pid = pid.clone();
        // A thread of its own: the host's futures are polled here, so callers need no runtime.
        let started = std::thread::Builder::new()
            .name("t3-isolated-host".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(run(launcher, requests, gone, host_pid));
            });
        if let Err(error) = started {
            log::warn!("t3-platform: the isolated host thread did not start: {error}");
        }
        Self {
            jobs,
            pid,
            _alive: alive,
        }
    }

    /// Replays `payload` to every helper this starts, before the request that needed it, so a
    /// helper replaced after a kill has the state (an opened database) its caller relies on.
    pub fn set_prelude(&self, payload: Option<Payload>) {
        let _ = self.jobs.send(Message::Prelude(payload));
    }

    /// Sends `payload` and waits for a reply of at most `max_reply` bytes. The whole call, starting
    /// a helper included, is bounded by `deadline`. On any error the helper has been killed and
    /// reaped by the time this returns.
    pub async fn call(
        &self,
        payload: Payload,
        deadline: Duration,
        max_reply: usize,
    ) -> Result<Vec<u8>, CallError> {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Message::Call(Job {
                payload,
                deadline,
                max_reply,
                reply,
            }))
            .map_err(|_| CallError::Unavailable)?;
        answer.await.unwrap_or(Err(CallError::Failed))
    }

    /// The running helper's process id, for diagnostics and tests.
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::Relaxed)).filter(|pid| *pid != 0)
    }
}

struct Live {
    process: SpawnedProcess,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

async fn run(
    launcher: Launcher,
    mut requests: jobs::UnboundedReceiver<Message>,
    mut gone: oneshot::Receiver<()>,
    pid: Arc<AtomicU32>,
) {
    let mut live: Option<Live> = None;
    let mut prelude: Option<Payload> = None;
    loop {
        let message = tokio::select! {
            biased;
            _ = &mut gone => break,
            message = requests.recv() => message,
        };
        let Job {
            payload,
            deadline,
            max_reply,
            reply,
        } = match message {
            Some(Message::Call(job)) => job,
            Some(Message::Prelude(next)) => {
                prelude = next;
                continue;
            }
            None => break,
        };
        // Nobody is waiting: a request abandoned before its turn is not sent.
        if reply.is_closed() {
            continue;
        }
        let work = exchange(
            &launcher,
            &mut live,
            prelude.as_ref(),
            &payload,
            deadline,
            max_reply,
            &pid,
        );
        let finished = tokio::select! {
            biased;
            _ = &mut gone => None,
            finished = tokio::time::timeout(deadline, work) => {
                Some(finished.unwrap_or(Err(CallError::Deadline)))
            }
        };
        let Some(outcome) = finished else {
            break;
        };
        if outcome.is_err() {
            discard(&mut live, &pid).await;
        }
        let _ = reply.send(outcome);
    }
    discard(&mut live, &pid).await;
}

/// Kills the helper and waits until it is gone.
async fn discard(live: &mut Option<Live>, pid: &AtomicU32) {
    pid.store(0, Ordering::Relaxed);
    if let Some(mut live) = live.take() {
        let _ = live.process.kill().await;
    }
}

async fn exchange(
    launcher: &Launcher,
    live: &mut Option<Live>,
    prelude: Option<&Payload>,
    payload: &Payload,
    deadline: Duration,
    max_reply: usize,
    pid: &AtomicU32,
) -> Result<Vec<u8>, CallError> {
    if live.is_none() {
        let started = start(launcher).await?;
        pid.store(started.process.id().unwrap_or(0), Ordering::Relaxed);
        let live = live.insert(started);
        if let Some(prelude) = prelude {
            send(live, prelude, deadline).await?;
            receive(live, PRELUDE_REPLY).await?;
        }
    }
    let live = live.as_mut().ok_or(CallError::Failed)?;
    send(live, payload, deadline).await?;
    receive(live, max_reply).await
}

async fn start(launcher: &Launcher) -> Result<Live, CallError> {
    let mut options = ProcessOptions::new(&launcher.program).args(launcher.args.iter());
    options.env = launcher.env.clone();
    options.timeout = None;
    options.check_exit = false;
    let mut process = t3_process::spawn(&options).map_err(|error| {
        log::warn!("t3-platform: the isolated helper did not start: {error}");
        CallError::Unavailable
    })?;
    let (Some(stdin), Some(stdout), Some(mut stderr)) = (
        process.stdin.take(),
        process.stdout.take(),
        process.stderr.take(),
    ) else {
        return Err(CallError::Unavailable);
    };
    // A helper that fills the pipe would block; nothing in it is read.
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    });
    let mut live = Live {
        process,
        stdin,
        stdout,
    };
    match tokio::time::timeout(HANDSHAKE, handshake(&mut live.stdout)).await {
        Ok(true) => Ok(live),
        _ => {
            let _ = live.process.kill().await;
            Err(CallError::Unavailable)
        }
    }
}

/// Reads until [`MAGIC`], skipping what precedes it.
async fn handshake(stdout: &mut ChildStdout) -> bool {
    let mut seen: Vec<u8> = Vec::new();
    let mut byte = [0_u8; 1];
    while seen.len() < MAGIC.len() + MAX_NOISE {
        if stdout.read_exact(&mut byte).await.is_err() {
            return false;
        }
        seen.push(byte[0]);
        if seen.ends_with(MAGIC) {
            return true;
        }
    }
    false
}

async fn send(live: &mut Live, payload: &Payload, deadline: Duration) -> Result<(), CallError> {
    let length = payload
        .head
        .len()
        .checked_add(payload.body.len())
        .and_then(|length| u32::try_from(length).ok())
        .ok_or(CallError::Failed)?;
    let millis = u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX);
    let write = async {
        live.stdin.write_all(&millis.to_le_bytes()).await?;
        live.stdin.write_all(&length.to_le_bytes()).await?;
        live.stdin.write_all(&payload.head).await?;
        live.stdin.write_all(&payload.body).await?;
        live.stdin.flush().await
    };
    write.await.map_err(|_| CallError::Failed)
}

async fn receive(live: &mut Live, max_reply: usize) -> Result<Vec<u8>, CallError> {
    let mut length = [0_u8; 4];
    live.stdout
        .read_exact(&mut length)
        .await
        .map_err(|_| CallError::Failed)?;
    let length = usize::try_from(u32::from_le_bytes(length)).map_err(|_| CallError::Failed)?;
    if length > max_reply {
        return Err(CallError::TooLarge);
    }
    let mut reply = vec![0_u8; length];
    live.stdout
        .read_exact(&mut reply)
        .await
        .map_err(|_| CallError::Failed)?;
    Ok(reply)
}

/// What a helper limits about itself.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How much more address space the helper may map than it had when it started, in bytes: the
    /// app's own executable and the libraries it loads are already mapped when it begins, and
    /// what they take is not the parser's. Enforced where the OS enforces it (Linux, Android,
    /// BSD); where it does not (macOS), a parser's own heap limit is the bound.
    pub memory_bytes: Option<u64>,
}

/// The helper's main loop: answers each request frame with `handler`'s reply (given the host's
/// deadline for it) until the host closes the pipe. Call it first thing in `main`, before anything else starts.
///
/// A request that outlives its deadline by [`SELF_EXIT_SLACK`] ends the process, so a helper
/// whose host died or failed to kill it does not spin on. On Linux the helper also dies with its
/// host.
pub fn serve(
    limits: Limits,
    mut handler: impl FnMut(&[u8], Duration) -> Vec<u8>,
) -> io::Result<()> {
    restrict(limits);
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    output.write_all(MAGIC)?;
    output.flush()?;
    loop {
        let mut header = [0_u8; 8];
        match input.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let millis = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if length > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        let mut request = vec![0_u8; length];
        input.read_exact(&mut request)?;
        let (finished, watching) = mpsc::channel::<()>();
        let deadline = Duration::from_millis(u64::from(millis));
        let allowed = deadline + SELF_EXIT_SLACK;
        std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = watching.recv_timeout(allowed) {
                std::process::exit(124);
            }
        });
        let reply = handler(&request, deadline);
        let _ = finished.send(());
        let length = u32::try_from(reply.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "reply too large"))?;
        output.write_all(&length.to_le_bytes())?;
        output.write_all(&reply)?;
        output.flush()?;
    }
}

#[cfg(unix)]
fn restrict(limits: Limits) {
    if let Some(extra) = limits.memory_bytes {
        let bytes = address_space_now().unwrap_or(0).saturating_add(extra);
        let bytes = nix::libc::rlim_t::try_from(bytes).unwrap_or(nix::libc::rlim_t::MAX);
        // macOS accepts this and does not enforce it; there is nothing else to do here.
        let _ =
            nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_AS, bytes, bytes);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL);
}

/// The address space this process has mapped, in bytes (`VmSize`), where `/proc` says.
#[cfg(unix)]
fn address_space_now() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kibibytes = status
        .lines()
        .find_map(|line| line.strip_prefix("VmSize:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    kibibytes.checked_mul(1024)
}

#[cfg(not(unix))]
fn restrict(_limits: Limits) {}
