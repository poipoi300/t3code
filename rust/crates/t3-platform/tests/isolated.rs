//! The isolated helper host against a real helper process: this test binary again, run as the
//! one test that serves requests.
#![cfg(not(target_arch = "wasm32"))]

use std::{hint::black_box, path::PathBuf, sync::Arc, time::Duration};

use futures::{FutureExt, executor::block_on};
use t3_platform::isolated::{
    CallError, Launcher, Limits, Payload, Slots, Worker, memory_limit_enforced,
    memory_limit_enforced_on,
};

/// Set in a helper's environment: [`serve_as_the_fixture_helper`] then serves.
const ENTRY: &str = "T3_PLATFORM_TEST_HELPER";
const SERVE: [&str; 4] = [
    "--exact",
    "serve_as_the_fixture_helper",
    "--nocapture",
    "--test-threads=1",
];
const REPLY: usize = 1024 * 1024;
/// Long enough that a finished call is never the deadline.
const LONG: Duration = Duration::from_secs(120);

/// Not a test of its own: [`launcher`] starts this binary on it. An ordinary run returns.
/// Request byte 0 picks what the helper does.
#[test]
fn serve_as_the_fixture_helper() {
    if std::env::var_os(ENTRY).is_none() {
        return;
    }
    let memory_bytes = std::env::var("FIXTURE_MEMORY_MIB")
        .ok()
        .and_then(|mib| mib.parse::<u64>().ok())
        .map(|mib| mib * 1024 * 1024);
    let mut flag = 0_u8;
    let served = t3_platform::isolated::serve(Limits { memory_bytes }, move |request, context| {
        match request.first() {
            // Echo the rest.
            Some(0) => request[1..].to_vec(),
            // Spin on the CPU until killed.
            Some(1) => loop {
                black_box(0_u64.wrapping_add(1));
            },
            // Touch that many times 16 MiB.
            Some(2) => {
                let mib = usize::from(request[1]) * 16;
                let mut memory = vec![0_u8; mib * 1024 * 1024];
                for byte in memory.iter_mut().step_by(4096) {
                    *byte = 1;
                }
                black_box(&memory);
                b"ok".to_vec()
            }
            // Sleep until killed.
            Some(3) => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            // Remember a fact.
            Some(4) => {
                flag = request[1];
                Vec::new()
            }
            // Say it.
            Some(5) => vec![flag],
            // Reply with 16 * n KiB.
            Some(6) => vec![7; usize::from(request[1]) * 16 * 1024],
            // Say this process's id.
            Some(7) => std::process::id().to_le_bytes().to_vec(),
            // Take n tenths of a second (three without n), then answer.
            Some(8) => {
                let tenths = request.get(1).copied().map_or(3, u64::from);
                std::thread::sleep(Duration::from_millis(100 * tenths));
                b"slow".to_vec()
            }
            // Say whether the memory limit holds.
            Some(9) => vec![u8::from(context.memory_limited)],
            _ => Vec::new(),
        }
    });
    std::process::exit(i32::from(served.is_err()));
}

/// A helper counted against slots of its own, so tests running together do not share them.
fn launcher() -> Launcher {
    Launcher::current_exe(SERVE)
        .expect("this test binary")
        .env(ENTRY, "1")
        .slots(Slots::new(8))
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

/// Waits until the helper is spinning on the request just sent.
fn started_working(pid: u32) {
    let before = cpu_seconds(pid).expect("running");
    let mut waited = 0;
    while cpu_seconds(pid).is_none_or(|cpu| cpu < before + 0.2) {
        waited += 1;
        assert!(waited < 3000, "the helper never started working");
        std::thread::sleep(Duration::from_millis(10));
    }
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
    started_working(pid);
    drop(viewing);
    gone(pid);
}

#[test]
fn only_linux_and_android_are_said_to_enforce_the_memory_limit() {
    for os in ["linux", "android"] {
        assert!(memory_limit_enforced_on(os), "{os}");
    }
    for os in ["macos", "windows", "ios", "freebsd", ""] {
        assert!(!memory_limit_enforced_on(os), "{os}");
    }
    assert_eq!(
        memory_limit_enforced(),
        memory_limit_enforced_on(std::env::consts::OS)
    );
}

/// What a helper started by `launcher` says about its memory limit.
fn says_memory_limited(launcher: Launcher) -> bool {
    let worker = Worker::new(launcher);
    block_on(worker.call(request(&[9]), LONG, REPLY)).expect("an answer") == [1]
}

#[test]
fn a_helper_knows_whether_its_memory_limit_holds() {
    assert_eq!(
        says_memory_limited(launcher().env("FIXTURE_MEMORY_MIB", "512")),
        memory_limit_enforced()
    );
    assert!(!says_memory_limited(launcher()), "none was asked for");
}

/// The parent's hard limit is below what the helper asks for, so asking fails; the parent's
/// holds all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_tighter_inherited_memory_limit_counts() {
    let this = std::env::current_exe().expect("this test binary");
    let args = ["-c", "ulimit -v 4194304 && exec \"$0\" \"$@\""]
        .map(std::ffi::OsString::from)
        .into_iter()
        .chain([this.into_os_string()])
        .chain(SERVE.map(std::ffi::OsString::from));
    let launcher = Launcher::new("sh", args)
        .env(ENTRY, "1")
        .env("FIXTURE_MEMORY_MIB", "8192")
        .slots(Slots::new(1));
    assert!(says_memory_limited(launcher));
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
    worker.set_prelude(Some((request(&[4, 42]), LONG)));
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

/// The helper's own watchdog, with a host that never kills it: this test writes the frames itself.
#[cfg(unix)]
#[test]
fn a_helper_whose_host_never_kills_it_ends_itself_without_exit_handlers() {
    use std::{
        io::Write,
        os::unix::process::ExitStatusExt,
        process::{Command, Stdio},
    };

    let mut helper = Command::new(std::env::current_exe().expect("this test binary"))
        .args(SERVE)
        .env(ENTRY, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("helper");
    let mut stdin = helper.stdin.take().expect("stdin");
    // A 100 ms deadline and the one-byte request that spins.
    let mut frame = 100_u32.to_le_bytes().to_vec();
    frame.extend(1_u32.to_le_bytes());
    frame.push(1);
    stdin.write_all(&frame).expect("request");
    stdin.flush().expect("sent");
    let pid = helper.id();
    gone(pid);
    let status = helper.wait().expect("ended");
    // SIGKILL: no destructor or `atexit` handler ran, so none could wait on a lock.
    assert_eq!(status.signal(), Some(9), "{status:?}");
}

#[test]
fn a_replacement_helper_is_given_the_prelude_its_own_time() {
    let worker = Worker::new(launcher());
    // Replayed first, and slower (3 s) than the whole deadline of the call that needs it.
    worker.set_prelude(Some((request(&[8, 30]), LONG)));
    assert_eq!(
        block_on(worker.call(request(b"\0page"), Duration::from_secs(2), REPLY)),
        Ok(b"page".to_vec())
    );
}

#[test]
fn a_prelude_over_its_own_budget_fails_the_call_and_leaves_no_helper() {
    let worker = Worker::new(launcher());
    worker.set_prelude(Some((request(&[3]), Duration::from_millis(500))));
    assert_eq!(
        block_on(worker.call(request(b"\0page"), LONG, REPLY)),
        Err(CallError::Deadline)
    );
    assert_eq!(worker.pid(), None);
}

#[test]
fn an_idle_helper_makes_room_when_every_slot_is_taken() {
    let launcher = launcher().slots(Slots::new(2));
    let first = Worker::new(launcher.clone());
    first.set_prelude(Some((request(&[4, 42]), LONG)));
    let second = Worker::new(launcher.clone());
    second.set_prelude(Some((request(&[4, 43]), LONG)));
    let idle = [pid_of(&first), pid_of(&second)];
    let third = Worker::new(launcher);
    let newest = pid_of(&third);
    assert!(exists(newest));
    assert!(
        idle.iter().filter(|pid| exists(**pid)).count() <= 1,
        "no more than two helpers live at once"
    );
    // An evicted worker takes a slot back and is restored by its prelude.
    for (worker, fact) in [(&first, 42), (&second, 43)] {
        assert_eq!(
            block_on(worker.call(request(&[5]), LONG, REPLY)),
            Ok(vec![fact])
        );
    }
}

#[test]
fn a_call_waits_for_a_busy_slot_and_says_so_when_none_comes_free() {
    let launcher = launcher().slots(Slots::new(1));
    let busy = Worker::new(launcher.clone());
    let pid = pid_of(&busy);
    let mut spinning = Box::pin(async move {
        busy.call(request(&[1]), Duration::from_secs(24 * 3600), REPLY)
            .await
    });
    assert!((&mut spinning).now_or_never().is_none());
    started_working(pid);
    let other = Worker::new(launcher);
    assert_eq!(
        block_on(other.call(request(b"\0x"), Duration::from_millis(500), REPLY)),
        Err(CallError::Busy)
    );
    assert_eq!(other.pid(), None, "no second helper was started");
    assert!(exists(pid), "a busy helper is not evicted");
    // The viewer holding the slot closes, and the waiting one gets it.
    drop(spinning);
    assert_eq!(
        block_on(other.call(request(b"\0y"), LONG, REPLY)),
        Ok(b"y".to_vec())
    );
}
