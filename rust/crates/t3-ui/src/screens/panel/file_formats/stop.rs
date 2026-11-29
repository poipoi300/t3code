//! Wall-clock deadline and cancellation for preview parsers that cannot yield (SQLite, fonts).
//!
//! TypeScript ran these in a worker and terminated it after 30 s (15 s per database request).
//! Native runs them on the blocking pool, where nothing can be terminated: the parser itself
//! polls [`Stop::is_set`] and is interrupted through [`Stop::on_cancel`]. WebAssembly has no
//! worker or thread here, so the parser runs inline on the UI thread under a strict budget.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nsh_core::time::Instant;

/// TS: the worker's lifetime for opening a database and for a font load.
pub(super) const OPEN_LIMIT: Duration = Duration::from_secs(30);
/// TS: one database page request.
pub(super) const PAGE_LIMIT: Duration = Duration::from_secs(15);
/// With no worker the whole parse blocks the only thread, so it gets a small budget.
#[cfg(target_arch = "wasm32")]
const INLINE_LIMIT: Duration = Duration::from_secs(2);

pub(super) fn limit(native: Duration) -> Duration {
    #[cfg(target_arch = "wasm32")]
    return native.min(INLINE_LIMIT);
    #[cfg(not(target_arch = "wasm32"))]
    native
}

type Interrupt = Box<dyn Fn() + Send + Sync>;

pub(super) struct Stop {
    cancelled: AtomicBool,
    deadline: Option<Instant>,
    interrupt: Mutex<Option<Interrupt>>,
}

impl Stop {
    pub(super) fn after(limit: Duration) -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            deadline: Instant::now().checked_add(limit),
            interrupt: Mutex::new(None),
        })
    }

    /// Cancelled, or past the deadline.
    pub(super) fn is_set(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Stops the work: polls see it at once and the registered interrupt aborts a call that is
    /// not polling (a SQLite b-tree walk is one opcode that never reaches the progress handler).
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(interrupt) = self.interrupt.lock()
            && let Some(interrupt) = interrupt.as_ref()
        {
            interrupt();
        }
    }

    /// Registers what aborts the work in progress when [`Stop::cancel`] runs.
    pub(super) fn on_cancel(&self, interrupt: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut slot) = self.interrupt.lock() {
            *slot = Some(Box::new(interrupt));
        }
        if self.cancelled.load(Ordering::Relaxed) {
            self.cancel();
        }
    }
}

/// Cancels the work when its task is dropped (the viewer closed) or abandoned.
#[cfg(not(target_arch = "wasm32"))]
struct CancelOnDrop(Option<Arc<Stop>>);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop.cancel();
        }
    }
}

/// Runs `compute` off the UI thread under a deadline. `None` when the deadline passed, the
/// work could not run, or `compute` panicked. Dropping the returned future cancels the work.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn guarded<T: Send + 'static>(
    limit: Duration,
    compute: impl FnOnce(Arc<Stop>) -> T + Send + 'static,
) -> Option<T> {
    use futures::future::{Either, select};
    use nsh_core::prelude::{blocking, timer};

    let stop = Stop::after(limit);
    let mut guard = CancelOnDrop(Some(stop.clone()));
    let work = blocking({
        let stop = stop.clone();
        move || compute(stop)
    });
    let expired = timer(limit);
    futures::pin_mut!(work, expired);
    match select(work, expired).await {
        Either::Left((done, _)) => {
            guard.0 = None;
            done.ok()
        }
        Either::Right(_) => None,
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn guarded<T>(limit: Duration, compute: impl FnOnce(Arc<Stop>) -> T) -> Option<T> {
    Some(compute(Stop::after(limit)))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use futures::FutureExt;

    use super::*;

    /// Turns a hang into a failure.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Dropping a runtime waits for its blocking tasks, which a failing test leaves spinning.
    struct Runtime(Option<tokio::runtime::Runtime>);

    impl Runtime {
        fn new() -> Self {
            Self(Some(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("runtime"),
            ))
        }

        fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
            self.0.as_ref().expect("runtime").enter()
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            if let Some(runtime) = self.0.take() {
                runtime.shutdown_background();
            }
        }
    }

    #[test]
    fn a_stop_past_its_deadline_is_set() {
        assert!(Stop::after(Duration::ZERO).is_set());
        assert!(!Stop::after(Duration::from_secs(3600)).is_set());
    }

    #[test]
    fn an_interrupt_registered_after_cancel_runs_at_once() {
        let stop = Stop::after(Duration::from_secs(3600));
        stop.cancel();
        let (ran, seen) = mpsc::channel();
        stop.on_cancel(move || ran.send(()).expect("receiver"));
        seen.recv_timeout(HANG_GUARD).expect("interrupted");
    }

    #[test]
    fn dropping_the_task_cancels_the_work() {
        let runtime = Runtime::new();
        let _enter = runtime.enter();
        let (finished, ended) = mpsc::channel();
        // One poll starts the work on the blocking pool; dropping the future is the viewer closing.
        let abandoned = guarded(Duration::from_secs(3600), move |stop| {
            while !stop.is_set() {
                std::thread::yield_now();
            }
            finished.send(()).expect("receiver");
        })
        .now_or_never();
        assert!(abandoned.is_none());
        ended.recv_timeout(HANG_GUARD).expect("the work stopped");
    }

    #[test]
    fn work_that_ignores_the_deadline_is_interrupted_when_it_passes() {
        let runtime = Runtime::new();
        let _enter = runtime.enter();
        let (finished, ended) = mpsc::channel();
        let outcome =
            futures::executor::block_on(guarded(Duration::from_millis(20), move |stop| {
                let interrupted = Arc::new(AtomicBool::new(false));
                let flag = interrupted.clone();
                stop.on_cancel(move || flag.store(true, Ordering::Relaxed));
                // Only the interrupt ends this, as for a SQLite walk that never polls.
                while !interrupted.load(Ordering::Relaxed) {
                    std::thread::yield_now();
                }
                finished.send(()).expect("receiver");
            }));
        assert!(
            outcome.is_none(),
            "the caller stops waiting at the deadline"
        );
        ended
            .recv_timeout(HANG_GUARD)
            .expect("the work was interrupted");
    }

    #[test]
    fn finished_work_is_returned_and_not_cancelled() {
        let runtime = Runtime::new();
        let _enter = runtime.enter();
        let was_cancelled = Arc::new(AtomicBool::new(false));
        let seen = was_cancelled.clone();
        let value = futures::executor::block_on(guarded(Duration::from_secs(3600), move |stop| {
            stop.on_cancel(move || seen.store(true, Ordering::Relaxed));
            7
        }));
        assert_eq!(value, Some(7));
        assert!(!was_cancelled.load(Ordering::Relaxed));
    }
}
