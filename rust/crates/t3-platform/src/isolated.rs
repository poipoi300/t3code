//! Untrusted parsing in a child process that can be killed.
//!
//! A parser such as ttf-parser or SQLite cannot be interrupted from outside, and a check that
//! re-reads the format to predict its cost can always be made to disagree with the real parser.
//! So the parse runs in a helper process: the host ([`Worker`]) kills it at a wall-clock deadline,
//! when the worker is dropped (the viewer closed) and when it exceeds the reply bound, and the
//! helper ([`serve`]) limits its own address space. Only so many helpers live at once
//! ([`Slots`]). Only bytes cross: a request frame in, a reply frame out. The TypeScript reference
//! did the same with a web worker it terminated after 30 s.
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
        Arc, LazyLock,
        atomic::{AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use t3_process::{Environment, ProcessOptions, SpawnedProcess};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout},
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc as jobs, oneshot},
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
/// Helpers alive at once in this process, for launchers not given [`Slots`] of their own.
const MAX_HELPERS: usize = 4;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// No helper could be started or none answered: run without isolation or refuse.
    #[error("the helper process is unavailable")]
    Unavailable,
    /// The deadline passed. A helper that was working on the request was killed and reaped
    /// before this was returned.
    #[error("the helper did not answer before the deadline")]
    Deadline,
    /// No [`Slots`] came free within the deadline: other helpers were busy all that time. The
    /// request was not sent and says nothing about its input; it can be made again.
    #[error("every helper was busy")]
    Busy,
    /// The reply was larger than the caller allows. The helper was killed.
    #[error("the helper's reply was too large")]
    TooLarge,
    /// The helper died (crashed, or killed for memory) or broke the framing.
    #[error("the helper process failed")]
    Failed,
}

/// How many helpers may live at once. A worker takes a slot to start a helper and gives it back
/// when that helper is gone. When none is free, an idle helper is killed to make room (its
/// worker's prelude restores it on its next call) and a busy one is waited for.
#[derive(Debug)]
pub struct Slots {
    free: Arc<Semaphore>,
    /// Workers waiting for a slot.
    waiting: AtomicUsize,
    /// Wakes one idle worker to give its slot up.
    wanted: Notify,
}

/// Counts one waiting worker for as long as it waits, however the wait ends.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Slots {
    pub fn new(helpers: usize) -> Arc<Self> {
        Arc::new(Self {
            free: Arc::new(Semaphore::new(helpers)),
            waiting: AtomicUsize::new(0),
            wanted: Notify::new(),
        })
    }

    fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<Slots>> = LazyLock::new(|| Slots::new(MAX_HELPERS));
        SHARED.clone()
    }

    async fn take(&self) -> Option<OwnedSemaphorePermit> {
        if let Ok(slot) = self.free.clone().try_acquire_owned() {
            return Some(slot);
        }
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.waiting);
        self.wanted.notify_one();
        self.free.clone().acquire_owned().await.ok()
    }

    fn is_wanted(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }
}

/// How to start a helper: the executable and its arguments. The default is the running
/// executable with a flag its `main` recognises.
#[derive(Clone, Debug)]
pub struct Launcher {
    program: OsString,
    args: Vec<OsString>,
    env: Environment,
    slots: Arc<Slots>,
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
            slots: Slots::shared(),
        }
    }

    /// Counts this launcher's helpers against `slots` and not the process's shared ones.
    #[must_use]
    pub fn slots(mut self, slots: Arc<Slots>) -> Self {
        self.slots = slots;
        self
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

/// What one [`Worker::call`] asks for.
struct Request {
    payload: Payload,
    deadline: Duration,
    max_reply: usize,
}

struct Job {
    request: Request,
    reply: oneshot::Sender<Result<Vec<u8>, CallError>>,
}

/// The request replayed to a replacement helper, and the time that may take.
struct Prelude {
    payload: Payload,
    budget: Duration,
}

enum Message {
    Call(Job),
    Prelude(Option<Prelude>),
}

/// One helper process at a time, started on the first call and again after it dies or is killed
/// (an idle one also to make room in its [`Slots`]). Requests run one after another.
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

    /// Replays the payload to every helper this starts from now on, before the request that
    /// needed it, so a replaced helper has the state (an opened database) its caller relies on.
    /// Its duration bounds starting that helper and replaying, apart from the call's deadline:
    /// state that was slow to build the first time does not use up a later request's time.
    pub fn set_prelude(&self, prelude: Option<(Payload, Duration)>) {
        let prelude = prelude.map(|(payload, budget)| Prelude { payload, budget });
        let _ = self.jobs.send(Message::Prelude(prelude));
    }

    /// Sends `payload` and waits for a reply of at most `max_reply` bytes. `deadline` bounds the
    /// request, starting a first helper included. Waiting for a free slot is bounded by the same
    /// duration, and replacing a helper by the prelude's own. On any error the helper has been
    /// killed and reaped by the time this returns.
    pub async fn call(
        &self,
        payload: Payload,
        deadline: Duration,
        max_reply: usize,
    ) -> Result<Vec<u8>, CallError> {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Message::Call(Job {
                request: Request {
                    payload,
                    deadline,
                    max_reply,
                },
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
    /// Held for as long as the helper lives; dropped after it has been killed.
    _slot: OwnedSemaphorePermit,
}

async fn run(
    launcher: Launcher,
    mut requests: jobs::UnboundedReceiver<Message>,
    mut gone: oneshot::Receiver<()>,
    pid: Arc<AtomicU32>,
) {
    let slots = launcher.slots.clone();
    let mut live: Option<Live> = None;
    let mut prelude: Option<Prelude> = None;
    loop {
        // An idle helper gives its slot to a worker that is waiting for one.
        if live.is_some() && requests.is_empty() && slots.is_wanted() {
            discard(&mut live, &pid).await;
        }
        let message = tokio::select! {
            biased;
            _ = &mut gone => break,
            message = requests.recv() => message,
            () = slots.wanted.notified(), if live.is_some() => continue,
        };
        let Job { request, mut reply } = match message {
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
        let mut slot = None;
        if live.is_none() {
            let taken = tokio::select! {
                biased;
                _ = &mut gone => break,
                () = reply.closed() => continue,
                taken = tokio::time::timeout(request.deadline, slots.take()) => taken,
            };
            let Ok(Some(taken)) = taken else {
                let _ = reply.send(Err(CallError::Busy));
                continue;
            };
            slot = Some(taken);
        }
        let work = exchange(&launcher, &mut live, slot, prelude.as_ref(), &request, &pid);
        let finished = tokio::select! {
            biased;
            _ = &mut gone => None,
            finished = work => Some(finished),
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

/// `work`, or [`CallError::Deadline`] after `limit`.
async fn within<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, CallError>>,
) -> Result<T, CallError> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or(Err(CallError::Deadline))
}

/// Kills the helper and waits until it is gone.
async fn discard(live: &mut Option<Live>, pid: &AtomicU32) {
    pid.store(0, Ordering::Relaxed);
    if let Some(mut live) = live.take() {
        let _ = live.process.kill().await;
    }
}

/// One request, starting a helper first where there is none (`slot` is then the new one's).
async fn exchange(
    launcher: &Launcher,
    live: &mut Option<Live>,
    slot: Option<OwnedSemaphorePermit>,
    prelude: Option<&Prelude>,
    request: &Request,
    pid: &AtomicU32,
) -> Result<Vec<u8>, CallError> {
    // A replacement helper: starting it and replaying the prelude have the prelude's own time.
    if live.is_none()
        && let Some(prelude) = prelude
    {
        let slot = slot.ok_or(CallError::Failed)?;
        within(prelude.budget, async {
            let live = live.insert(start(launcher, slot, pid).await?);
            send(live, &prelude.payload, prelude.budget).await?;
            receive(live, PRELUDE_REPLY).await
        })
        .await?;
        return within(request.deadline, ask(live, request)).await;
    }
    within(request.deadline, async {
        if live.is_none() {
            let slot = slot.ok_or(CallError::Failed)?;
            *live = Some(start(launcher, slot, pid).await?);
        }
        ask(live, request).await
    })
    .await
}

/// Sends the request to the running helper and reads its reply.
async fn ask(live: &mut Option<Live>, request: &Request) -> Result<Vec<u8>, CallError> {
    let live = live.as_mut().ok_or(CallError::Failed)?;
    send(live, &request.payload, request.deadline).await?;
    receive(live, request.max_reply).await
}

async fn start(
    launcher: &Launcher,
    slot: OwnedSemaphorePermit,
    pid: &AtomicU32,
) -> Result<Live, CallError> {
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
        _slot: slot,
    };
    match tokio::time::timeout(HANDSHAKE, handshake(&mut live.stdout)).await {
        Ok(true) => {
            pid.store(live.process.id().unwrap_or(0), Ordering::Relaxed);
            Ok(live)
        }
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

/// Whether this OS holds a helper to its [`Limits::memory_bytes`]. Where it does not, only the
/// deadline stops a parser that keeps allocating, and it can take all of the machine's memory
/// well before then: do not hand a helper input whose parser has no bound of its own.
///
/// This goes by the OS alone. A sandbox can still refuse the call that sets the limit, which only
/// the helper can see: it checks [`Context::memory_limited`].
pub fn memory_limit_enforced() -> bool {
    memory_limit_enforced_on(std::env::consts::OS)
}

/// [`memory_limit_enforced`] for the OS [`std::env::consts::OS`] calls `os`. Linux and Android
/// enforce the address-space limit; macOS accepts it and does not, and Windows is given none.
/// An OS not named here has not been shown to.
pub fn memory_limit_enforced_on(os: &str) -> bool {
    matches!(os, "linux" | "android")
}

/// What a helper limits about itself.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How much more address space the helper may map than it had when it started, in bytes: the
    /// app's own executable and the libraries it loads are already mapped when it begins, and
    /// what they take is not the parser's. Enforced where [`memory_limit_enforced`] says so;
    /// elsewhere a parser's own heap limit is the only bound.
    pub memory_bytes: Option<u64>,
}

/// What [`serve`] tells its handler about a request, beside the bytes.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    /// How long the host waits for the reply.
    pub deadline: Duration,
    /// Whether this helper is held to [`Limits::memory_bytes`]: its OS enforces such a limit
    /// ([`memory_limit_enforced`]) and the limit read back as set, which it does not where a
    /// sandbox refused it. False when no limit was asked for.
    pub memory_limited: bool,
}

/// The helper's main loop: answers each request frame with `handler`'s reply (given the
/// request's [`Context`]) until the host closes the pipe. Call it first thing in `main`, before
/// anything else starts.
///
/// A request that outlives its deadline by [`SELF_EXIT_SLACK`] ends the process, so a helper
/// whose host died or failed to kill it does not spin on. On Linux the helper also dies with its
/// host.
pub fn serve(limits: Limits, mut handler: impl FnMut(&[u8], Context) -> Vec<u8>) -> io::Result<()> {
    let memory_limited = restrict(limits);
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
                end_at_once();
            }
        });
        let reply = handler(
            &request,
            Context {
                deadline,
                memory_limited,
            },
        );
        let _ = finished.send(());
        let length = u32::try_from(reply.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "reply too large"))?;
        output.write_all(&length.to_le_bytes())?;
        output.write_all(&reply)?;
        output.flush()?;
    }
}

/// Ends this process without running destructors or `atexit` handlers, which could wait for a
/// lock the overrunning request holds. Unix kills itself (`_exit` is not callable without
/// `unsafe`); elsewhere `abort` is the immediate end.
fn end_at_once() -> ! {
    #[cfg(unix)]
    let _ = nix::sys::signal::kill(nix::unistd::Pid::this(), nix::sys::signal::Signal::SIGKILL);
    std::process::abort()
}

/// Applies `limits` to this process. Whether it is now held to the memory limit.
#[cfg(unix)]
fn restrict(limits: Limits) -> bool {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};

    // `nix` has `prctl` on Linux only.
    #[cfg(target_os = "linux")]
    let _ = nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL);
    limits.memory_bytes.is_some_and(|extra| {
        let bytes = address_space_now().unwrap_or(0).saturating_add(extra);
        let bytes = nix::libc::rlim_t::try_from(bytes).unwrap_or(nix::libc::rlim_t::MAX);
        let limited = limit_address_space(
            bytes,
            |bytes| setrlimit(Resource::RLIMIT_AS, bytes, bytes),
            || getrlimit(Resource::RLIMIT_AS),
        );
        // macOS reads the limit back and does not enforce it.
        limited && memory_limit_enforced()
    })
}

/// Sets the address-space limit to `bytes` and reads it back (soft, hard): whether one of at most
/// `bytes` is in force. A tighter limit inherited from the parent holds although setting this one
/// fails. A sandbox that refuses the call, or the read, leaves no limit to count on.
#[cfg(unix)]
fn limit_address_space(
    bytes: nix::libc::rlim_t,
    set: impl FnOnce(nix::libc::rlim_t) -> nix::Result<()>,
    get: impl FnOnce() -> nix::Result<(nix::libc::rlim_t, nix::libc::rlim_t)>,
) -> bool {
    // What counts is the limit read back, not what asking for it returned.
    let _ = set(bytes);
    get().is_ok_and(|(soft, _)| soft != nix::libc::RLIM_INFINITY && soft <= bytes)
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
fn restrict(_limits: Limits) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use nix::{errno::Errno, libc::RLIM_INFINITY};

    use super::limit_address_space;

    #[test]
    fn a_limit_counts_only_when_it_reads_back() {
        let set = |_| Ok(());
        let denied = |_| Err(Errno::EPERM);
        let reads = |soft| move || Ok((soft, soft));
        assert!(limit_address_space(100, set, reads(100)));
        // A sandbox refuses the call, and no limit was there before.
        assert!(!limit_address_space(100, denied, reads(RLIM_INFINITY)));
        // The call is accepted and dropped.
        assert!(!limit_address_space(100, set, reads(RLIM_INFINITY)));
        assert!(!limit_address_space(100, set, reads(101)));
        // The sandbox refuses the read as well (glibc makes both with `prlimit64`).
        assert!(!limit_address_space(100, denied, || Err(Errno::EPERM)));
        assert!(!limit_address_space(100, set, || Err(Errno::EPERM)));
        // A tighter limit inherited from the parent holds.
        assert!(limit_address_space(100, denied, reads(50)));
        // A size past what a limit can say is no limit.
        assert!(!limit_address_space(
            RLIM_INFINITY,
            set,
            reads(RLIM_INFINITY)
        ));
    }
}
