//! The isolated helper host against a real helper process (`tests/support/isolated_worker.rs`).
#![cfg(not(target_arch = "wasm32"))]

use std::{path::PathBuf, sync::Arc, time::Duration};

use futures::{FutureExt, executor::block_on};
use t3_platform::isolated::{CallError, Launcher, Payload, Worker};

const FIXTURE: &str = env!("CARGO_BIN_EXE_isolated-worker-fixture");
const REPLY: usize = 1024 * 1024;
/// Long enough that a finished call is never the deadline.
const LONG: Duration = Duration::from_secs(120);

fn launcher() -> Launcher {
    Launcher::new(FIXTURE, [] as [&str; 0])
}

fn request(bytes: &[u8]) -> Payload {
    Payload::from(bytes.to_vec())
}

fn exists(pid: u32) -> bool {
    PathBuf::from(format!("/proc/{pid}")).exists()
}

/// User and system CPU seconds the process has used, from `/proc/<pid>/stat`.
fn cpu_seconds(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = stat.rsplit_once(')')?.1;
    let fields = after_name.split_whitespace().collect::<Vec<_>>();
    let ticks = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    Some(ticks / 100.0)
}

#[test]
fn a_call_gets_its_reply_and_the_helper_is_reused() {
    let worker = Worker::new(launcher());
    assert_eq!(
        block_on(worker.call(request(b"\0abc"), LONG, REPLY)),
        Ok(b"abc".to_vec())
    );
    let first = worker.pid().expect("running");
    assert_eq!(
        block_on(worker.call(request(b"\0def"), LONG, REPLY)),
        Ok(b"def".to_vec())
    );
    assert_eq!(worker.pid(), Some(first));
}

#[test]
fn a_body_travels_after_the_head() {
    let worker = Worker::new(launcher());
    let body = Arc::new(vec![9_u8; 3 * 1024 * 1024]);
    let reply =
        block_on(worker.call(Payload::new(vec![0, 1], body), LONG, 8 * 1024 * 1024)).expect("echo");
    assert_eq!(reply.len(), 1 + 3 * 1024 * 1024);
    assert!(reply[1..].iter().all(|byte| *byte == 9));
}

#[test]
fn a_helper_that_spins_is_killed_at_the_deadline_and_stops_using_the_cpu() {
    let worker = Worker::new(launcher());
    let deadline = Duration::from_millis(1500);
    let (watched, sampled) = std::sync::mpsc::channel();
    let worker_pid = block_on(worker.call(request(&[7]), LONG, REPLY))
        .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("four bytes")))
        .expect("pid");
    // Sample the helper's CPU while it spins, from outside it.
    let sampler = std::thread::spawn(move || {
        let mut last = 0.0;
        while let Some(cpu) = cpu_seconds(worker_pid) {
            last = cpu;
            std::thread::sleep(Duration::from_millis(50));
        }
        watched.send(last).expect("receiver");
    });
    assert_eq!(
        block_on(worker.call(request(&[1]), deadline, REPLY)),
        Err(CallError::Deadline)
    );
    // The helper was reaped before the call returned: nothing is left to use the CPU.
    assert!(
        !exists(worker_pid),
        "the helper is gone when the call returns"
    );
    let used = sampled
        .recv_timeout(Duration::from_secs(30))
        .expect("sampler ended");
    sampler.join().expect("sampler");
    assert!(
        (1.0..4.0).contains(&used),
        "the helper spun until the deadline and no longer: {used} s"
    );
    // A new helper answers the next call.
    assert_eq!(
        block_on(worker.call(request(b"\0again"), LONG, REPLY)),
        Ok(b"again".to_vec())
    );
    assert_ne!(worker.pid(), Some(worker_pid));
}

fn pid_of(worker: &Worker) -> u32 {
    block_on(worker.call(request(&[7]), LONG, REPLY))
        .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("four bytes")))
        .expect("pid")
}

/// Hands `payload` to the worker and stops waiting for the reply.
fn abandon(worker: &Worker, payload: Payload, deadline: Duration) {
    assert!(
        worker
            .call(payload, deadline, REPLY)
            .now_or_never()
            .is_none()
    );
}

#[test]
fn a_request_nobody_waits_for_any_more_does_not_cost_the_helper() {
    // A page the reader has already turned past: the helper holds an opened file.
    let worker = Worker::new(launcher());
    let helper = pid_of(&worker);
    abandon(&worker, request(&[8]), LONG);
    assert_eq!(pid_of(&worker), helper, "the same helper answers the next");
}

#[test]
fn a_request_abandoned_before_its_turn_is_not_sent() {
    let worker = Worker::new(launcher());
    abandon(&worker, request(&[8]), LONG);
    // Queued behind the slow one, and abandoned there: it would set the helper's fact.
    abandon(&worker, request(&[4, 9]), LONG);
    assert_eq!(
        block_on(worker.call(request(&[5]), LONG, REPLY)),
        Ok(vec![0])
    );
}

/// Waits for a process to exit, failing instead of hanging.
fn gone(pid: u32) {
    let mut waited = 0;
    while exists(pid)
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z"))
    {
        waited += 1;
        assert!(waited < 3000, "the helper outlived its worker");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn dropping_the_worker_kills_an_idle_helper() {
    let worker = Worker::new(launcher());
    let pid = pid_of(&worker);
    assert!(exists(pid));
    drop(worker);
    gone(pid);
}

#[test]
fn dropping_the_worker_kills_a_busy_helper() {
    // The viewer closing while the parser runs: a deadline a day away, so only the drop ends it.
    let worker = Worker::new(launcher());
    let pid = pid_of(&worker);
    // The viewer's own future, which owns the worker. A call dropped before its turn would never
    // be sent, so wait until the helper is spinning.
    let mut viewing = Box::pin(async move {
        worker
            .call(request(&[1]), Duration::from_secs(24 * 3600), REPLY)
            .await
    });
    assert!((&mut viewing).now_or_never().is_none());
    let mut waited = 0;
    while cpu_seconds(pid).is_none_or(|cpu| cpu < 0.2) {
        waited += 1;
        assert!(waited < 3000, "the helper never started working");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(viewing);
    gone(pid);
}

#[test]
fn a_helper_over_its_memory_limit_fails_and_is_replaced() {
    let worker = Worker::new(launcher().env("FIXTURE_MEMORY_MIB", "512"));
    // The limit is 512 MiB beyond what the helper had mapped when it started: 640 MiB does not
    // fit, 64 MiB does.
    assert_eq!(
        block_on(worker.call(request(&[2, 40]), LONG, REPLY)),
        Err(CallError::Failed)
    );
    assert_eq!(
        block_on(worker.call(request(&[2, 4]), LONG, REPLY)),
        Ok(b"ok".to_vec()),
        "64 MiB fits and a new helper answers"
    );
}

#[test]
fn a_reply_over_the_bound_is_refused_and_the_helper_killed() {
    let worker = Worker::new(launcher());
    assert_eq!(
        block_on(worker.call(request(&[6, 64]), LONG, 512 * 1024)),
        Err(CallError::TooLarge)
    );
    assert_eq!(
        block_on(worker.call(request(&[6, 8]), LONG, 512 * 1024)).map(|bytes| bytes.len()),
        Ok(128 * 1024)
    );
}

#[test]
fn a_prelude_is_replayed_to_a_replacement_helper() {
    let worker = Worker::new(launcher());
    worker.set_prelude(Some(request(&[4, 42])));
    assert_eq!(
        block_on(worker.call(request(&[5]), LONG, REPLY)),
        Ok(vec![42])
    );
    assert_eq!(
        block_on(worker.call(request(&[3]), Duration::from_millis(300), REPLY)),
        Err(CallError::Deadline)
    );
    assert_eq!(
        block_on(worker.call(request(&[5]), LONG, REPLY)),
        Ok(vec![42]),
        "the new helper was given the prelude first"
    );
}

#[test]
fn a_program_that_is_not_a_helper_is_unavailable() {
    let missing = Worker::new(Launcher::new("/nonexistent/t3-helper", [] as [&str; 0]));
    assert_eq!(
        block_on(missing.call(request(b"\0x"), LONG, REPLY)),
        Err(CallError::Unavailable)
    );
    // `true` exits without the handshake.
    let silent = Worker::new(Launcher::new("true", [] as [&str; 0]));
    assert_eq!(
        block_on(silent.call(request(b"\0x"), LONG, REPLY)),
        Err(CallError::Unavailable)
    );
}
