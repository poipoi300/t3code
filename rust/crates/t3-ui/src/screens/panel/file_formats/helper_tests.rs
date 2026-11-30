//! The preview helper process against the inputs of review round 2.
//!
//! Each test starts the real helper: this test binary again, run as the one test that serves
//! requests. What these show is the boundary, so every hostile font is decoded with the work
//! estimate switched off (`precheck: false`) and the helper's CPU and memory are sampled from
//! outside through `/proc`, not inferred from the call returning.

use std::{
    future::Future,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use futures::{FutureExt, executor::block_on};
use t3_platform::isolated::{CallError, Launcher, Payload, Slots, Worker};

use super::{
    font::{Raw, Refusal},
    font_fixtures::{composite_font, missing_components_font, subroutine_chain},
    font_work_tests::{fd_array_without_ros, repeated_charstrings},
    hostile::{generated_chain, nested_views},
    isolate::{Helper, load_font, open_database, open_office, open_pdf},
    office::OfficeKind,
    stop::Stop,
    wire,
};

pub(super) const ENTRY: &str = "T3_UI_TEST_PREVIEW_HELPER";
const MARK: &str = "T3_UI_TEST_PREVIEW_MARK";
const SERVE_TEST: &str = "screens::panel::file_formats::helper_tests::serve_as_the_preview_helper";
const HANG_GUARD: Duration = Duration::from_secs(120);
/// The helper's deadline for a hostile input: long enough to see it spin, short enough for a test.
const DEADLINE: Duration = Duration::from_secs(2);

/// Not a test of its own: [`launcher`] starts this binary on it, and it serves requests the way
/// a shell's `main` does through `run_preview_helper_if_requested`. With the value `spin` it
/// answers nothing: every request keeps it busy until it is killed. With `uncapped` it serves
/// with no memory limit. An ordinary run returns.
#[test]
fn serve_as_the_preview_helper() {
    match std::env::var(ENTRY).as_deref() {
        Ok("spin") => {
            let limits = t3_platform::isolated::Limits { memory_bytes: None };
            let served = t3_platform::isolated::serve(limits, |_, _| {
                loop {
                    std::hint::spin_loop();
                }
            });
            std::process::exit(i32::from(served.is_err()));
        }
        Ok("uncapped") => {
            let limits = t3_platform::isolated::Limits { memory_bytes: None };
            std::process::exit(super::helper::serve_within(limits));
        }
        Ok(_) => std::process::exit(super::helper::serve()),
        Err(_) => {}
    }
}

pub(super) fn launcher() -> Launcher {
    Launcher::current_exe(["--exact", SERVE_TEST, "--nocapture", "--test-threads=1"])
        .expect("this test binary")
        .env(ENTRY, "1")
        // Slots of its own: tests running together must not wait for each other's helpers.
        .slots(Slots::new(2))
}

/// User and system CPU seconds of a process, from `/proc/<pid>/stat`.
fn cpu_seconds(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    let ticks = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    Some(ticks / 100.0)
}

fn rss_kib(pid: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub(super) fn exists(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z"))
}

/// What a sampling thread saw of one helper.
#[derive(Default, Clone, Copy, Debug)]
pub(super) struct Seen {
    pub pid: u32,
    pub cpu: f64,
    pub rss_kib: u64,
}

/// Samples whichever helper `worker` has running, every 20 ms, until [`Watch::stop`].
pub(super) struct Watch {
    seen: Arc<Mutex<Seen>>,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub(super) fn start(worker: &Arc<Worker>) -> Self {
        Self::of(worker.clone(), |worker| worker.pid())
    }

    /// Samples the helper `pid` names on `owner`, which need not hand its worker out.
    pub(super) fn of<T: Send + Sync + 'static>(
        owner: Arc<T>,
        pid: impl Fn(&T) -> Option<u32> + Send + 'static,
    ) -> Self {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let done = Arc::new(AtomicBool::new(false));
        let (shared, stop) = (seen.clone(), done.clone());
        let thread = std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(pid) = pid(&owner)
                    && let Ok(mut seen) = shared.lock()
                {
                    seen.pid = pid;
                    seen.cpu = seen.cpu.max(cpu_seconds(pid).unwrap_or(0.0));
                    seen.rss_kib = seen.rss_kib.max(rss_kib(pid).unwrap_or(0));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            seen,
            done,
            thread: Some(thread),
        }
    }

    pub(super) fn stop(mut self) -> Seen {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("sampler");
        }
        *self.seen.lock().expect("sampled")
    }
}

fn font_request(bytes: Vec<u8>, precheck: bool) -> Payload {
    Payload::new(wire::font_head(precheck), Arc::new(bytes))
}

/// A hostile font with the estimate off must be killed at the deadline, not left to run.
fn assert_font_is_killed_at_the_deadline(name: &str, font: Vec<u8>) {
    let worker = Arc::new(Worker::new(launcher()));
    let watch = Watch::start(&worker);
    let outcome = block_on(worker.call(font_request(font, false), DEADLINE, wire::MAX_REPLY));
    let seen = watch.stop();
    eprintln!(
        "PROBE font {name}: {outcome:?}, helper pid {} used {:.2} s of CPU (deadline {DEADLINE:?}), peak {} MiB, gone: {}",
        seen.pid,
        seen.cpu,
        seen.rss_kib / 1024,
        !exists(seen.pid)
    );
    assert_eq!(outcome, Err(CallError::Deadline), "{name}");
    assert_ne!(seen.pid, 0, "{name}: the helper was seen running");
    assert!(
        !exists(seen.pid),
        "{name}: pid {} still exists after the deadline",
        seen.pid
    );
    // It spun until the deadline: the sampled CPU shows the work was real and was cut off.
    assert!(
        (1.0..DEADLINE.as_secs_f64() + 2.0).contains(&seen.cpu),
        "{name}: the helper used {:.2} s of CPU",
        seen.cpu
    );
    // And nothing is left to use more: the pid is gone and its CPU time cannot grow.
    assert!(cpu_seconds(seen.pid).is_none(), "{name}");
}

#[test]
fn a_font_with_a_repeated_charstrings_operator_is_killed_at_the_deadline() {
    assert_font_is_killed_at_the_deadline(
        "duplicate Top DICT entry",
        repeated_charstrings(&subroutine_chain(100, 9)),
    );
}

#[test]
fn a_font_with_an_fd_array_and_no_ros_is_killed_at_the_deadline() {
    assert_font_is_killed_at_the_deadline(
        "FDArray without ROS",
        fd_array_without_ros(&subroutine_chain(100, 9)),
    );
}

#[test]
fn a_font_whose_components_point_past_the_glyph_count_is_killed_at_the_deadline() {
    assert_font_is_killed_at_the_deadline(
        "glyf component past the glyph count",
        missing_components_font(16_000, 20_000),
    );
}

#[test]
fn the_work_estimate_still_refuses_the_same_fonts_at_once() {
    let worker = Worker::new(launcher());
    for font in [
        repeated_charstrings(&subroutine_chain(100, 9)),
        fd_array_without_ros(&subroutine_chain(100, 9)),
        missing_components_font(16_000, 20_000),
    ] {
        let reply = block_on(worker.call(font_request(font, true), HANG_GUARD, wire::MAX_REPLY))
            .expect("answered, not killed");
        assert_eq!(wire::read_font_reply(&reply), Some(Err(Refusal::Damaged)));
    }
}

#[test]
fn a_font_decodes_in_the_helper() {
    let helper = Helper::provided(launcher());
    let bytes = Arc::new(composite_font(4, 2, false));
    match block_on(load_font(helper, bytes)) {
        super::isolate::FontOutcome::Specimen(_) => {}
        _ => panic!("a small composite font previews through the helper"),
    }
    // The same font decoded here gives the same outlines the helper sent.
    let local = Raw::decode(
        &composite_font(4, 2, false),
        &Stop::after(Duration::from_secs(3600)),
        super::font::Mode::Helper { precheck: true },
    )
    .expect("decodes here");
    let worker = Worker::new(launcher());
    let reply = block_on(worker.call(
        font_request(composite_font(4, 2, false), true),
        HANG_GUARD,
        wire::MAX_REPLY,
    ))
    .expect("reply");
    assert_eq!(wire::read_font_reply(&reply), Some(Ok(local)));
}

/// The child process that was started with `mark` in its environment.
fn marked_helper(mark: &str) -> Option<u32> {
    let wanted = format!("{MARK}={mark}");
    std::fs::read_dir("/proc").ok()?.find_map(|entry| {
        let pid = entry.ok()?.file_name().to_str()?.parse::<u32>().ok()?;
        std::fs::read(format!("/proc/{pid}/environ"))
            .ok()?
            .split(|byte| *byte == 0)
            .any(|variable| variable == wanted.as_bytes())
            .then_some(pid)
    })
}

/// Waits until `done`, failing instead of hanging. Far shorter than any helper deadline, so
/// what ends the wait is not the deadline.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{what}");
}

/// Starts `preview`, a viewer's own future, against a helper that never answers, and drops it
/// once the helper is working: the viewer closing.
fn assert_dropping_kills_the_helper<T>(
    mark: &str,
    preview: impl FnOnce(Helper) -> std::pin::Pin<Box<dyn Future<Output = T>>>,
) {
    let spinning =
        Launcher::current_exe(["--exact", SERVE_TEST, "--nocapture", "--test-threads=1"])
            .expect("this test binary")
            .env(ENTRY, "spin")
            .env(MARK, mark)
            .slots(Slots::new(1));
    let mut open = preview(Helper::provided(spinning));
    assert!(open.as_mut().now_or_never().is_none(), "{mark}");
    let mut pid = 0;
    wait_until("the helper never started working", || {
        pid = marked_helper(mark).unwrap_or(0);
        pid != 0 && cpu_seconds(pid).is_some_and(|cpu| cpu >= 0.2)
    });
    drop(open);
    wait_until("the helper outlived the viewer", || !exists(pid));
}

#[test]
fn closing_the_viewer_kills_the_helper_that_is_working() {
    let bytes = Arc::new(composite_font(4, 2, false));
    let font = bytes.clone();
    let office = bytes.clone();
    let pdf = bytes.clone();
    assert_dropping_kills_the_helper("office", move |helper| {
        Box::pin(open_office(helper, OfficeKind::Word, office))
    });
    assert_dropping_kills_the_helper("pdf", move |helper| Box::pin(open_pdf(helper, pdf)));
    assert_dropping_kills_the_helper("font", move |helper| Box::pin(load_font(helper, font)));
    assert_dropping_kills_the_helper("database", move |helper| {
        Box::pin(open_database(helper, bytes))
    });
}

/// Opens `bytes` in a helper and runs the statement the old table listing ran, to show that
/// SQLite work no check prevents is bounded by the helper's limits.
fn assert_sqlite_work_is_bounded(name: &str, bytes: Vec<u8>) {
    let worker = Arc::new(Worker::new(launcher()));
    let opened = block_on(worker.call(
        Payload::new(wire::open_head(), Arc::new(bytes)),
        HANG_GUARD,
        wire::MAX_REPLY,
    ))
    .expect("opened");
    let tables = wire::read_open_reply(&opened)
        .and_then(Result::ok)
        .expect("tables");
    assert_eq!(
        tables.len(),
        1,
        "{name}: only the table is listed, and no view was compiled"
    );
    let watch = Watch::start(&worker);
    let mut statement = vec![wire::SQL];
    statement.extend(b"SELECT name FROM pragma_table_list");
    let outcome = block_on(worker.call(Payload::from(statement), Duration::from_secs(10), 1024));
    let seen = watch.stop();
    eprintln!(
        "PROBE sqlite {name}: {outcome:?}, helper pid {} used {:.2} s of CPU, peak RSS {} MiB, alive after: {}",
        seen.pid,
        seen.cpu,
        seen.rss_kib / 1024,
        exists(seen.pid)
    );
    // SQLite either gives up (its heap limit, or the progress handler at the deadline) and the
    // helper answers with nothing, or the host kills it at the deadline.
    match outcome {
        Ok(reply) => {
            assert!(reply.is_empty(), "{name}: counted rows of a view listing");
            let pid = worker.pid().expect("the helper lives");
            let before = cpu_seconds(pid).expect("cpu");
            std::thread::sleep(Duration::from_millis(500));
            let after = cpu_seconds(pid).expect("cpu");
            assert!(
                after - before < 0.25,
                "{name}: still working: {before} -> {after}"
            );
        }
        Err(CallError::Deadline | CallError::Failed) => {
            assert!(!exists(seen.pid), "{name}: pid {} survived", seen.pid);
        }
        Err(other) => panic!("{name}: {other:?}"),
    }
    // The address-space limit is 2 GiB; the unbounded statement needs 4.9 GB or more.
    assert!(
        seen.rss_kib < 2 * 1024 * 1024,
        "{name}: the helper reached {} MiB",
        seen.rss_kib / 1024
    );
}

#[test]
fn nested_views_cannot_run_the_helper_out_of_memory_or_time() {
    // 49 KB: 2.4 GB and about two minutes of CPU in round 2.
    assert_sqlite_work_is_bounded("hub_8_14", nested_views(8, 14, 1));
    // 400 KB: 4.9 GB. 1.6 MB: more than 6 GB within ten seconds.
    assert_sqlite_work_is_bounded("wide_1_15_500", nested_views(1, 15, 500));
    assert_sqlite_work_is_bounded("wide_1_15_2000", nested_views(1, 15, 2000));
}

#[test]
fn a_database_opens_pages_and_survives_the_helper_being_killed() {
    let bytes = Arc::new({
        let connection = rusqlite::Connection::open_in_memory().expect("fixture");
        connection
            .execute_batch(
                "CREATE TABLE t(a, b);
                 WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<120)
                 INSERT INTO t SELECT n, printf('%05d', n) FROM ids;",
            )
            .expect("rows");
        connection
            .serialize(rusqlite::MAIN_DB)
            .expect("encode")
            .to_vec()
    });
    let opened = Arc::new(
        block_on(open_database(Helper::provided(launcher()), bytes)).expect("opens in the helper"),
    );
    assert_eq!(opened.tables.len(), 1);
    assert_eq!(opened.tables[0].count, 120);
    let first = block_on(opened.clone().page(0, 0)).expect("first page");
    assert_eq!(first.rows.len(), 50);
    assert_eq!(first.rows[0], ["1", "00001"]);
    let before = opened
        .helper()
        .expect("a helper process")
        .pid()
        .expect("running");
    // A hostile font's deadline kills the helper, as a page that overran would.
    let worker = opened.helper().expect("helper");
    let killed = block_on(worker.call(
        font_request(missing_components_font(16_000, 20_000), false),
        Duration::from_millis(400),
        wire::MAX_REPLY,
    ));
    assert_eq!(killed, Err(CallError::Deadline));
    assert!(!exists(before));
    // The next page starts a new helper, which is first told to open the file again.
    let last = block_on(opened.clone().page(0, 2)).expect("a page after the kill");
    assert_eq!(last.rows.len(), 20);
    assert_ne!(opened.helper().and_then(Worker::pid), Some(before));
}

/// The page of the generated chain's table, as the viewer asks for it.
fn chain_page(helper: Helper) -> Result<Vec<Vec<String>>, String> {
    let opened =
        Arc::new(block_on(open_database(helper, Arc::new(generated_chain(30)))).expect("opens"));
    let table = opened
        .tables
        .iter()
        .position(|table| table.name == "x0")
        .expect("listed");
    block_on(opened.page(table, 0)).map(|page| page.rows)
}

#[test]
fn a_generated_column_chain_is_refused_by_the_helper() {
    assert_eq!(
        chain_page(Helper::provided(launcher())),
        Err("This database is too large or complex to preview.".to_owned())
    );
}

#[test]
fn a_generated_column_chain_pages_without_a_helper() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = runtime.enter();
    let missing = Helper::provided(Launcher::new("/nonexistent/helper", [] as [&str; 0]));
    let rows = chain_page(missing).expect("a page");
    assert_eq!(rows[0][1..], vec!["[generated column]"; 30]);
    runtime.shutdown_background();
}

#[test]
fn only_a_host_that_answers_helper_starts_is_given_one() {
    // A runner whose `main` never calls `run_preview_helper_if_requested` (the one `nsh package`
    // generates) would run the whole app a second time if it were started as a helper.
    assert!(super::helper::default_launcher().is_none());
    super::helper::run_preview_helper_if_requested();
    assert!(super::helper::default_launcher().is_some());
}

#[test]
fn a_helper_that_cannot_start_leaves_the_inline_path() {
    // The inline path runs on the blocking pool, which wants a runtime.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = runtime.enter();
    let missing = Helper::provided(Launcher::new("/nonexistent/helper", [] as [&str; 0]));
    let outcome = block_on(load_font(missing, Arc::new(composite_font(4, 2, false))));
    assert!(
        matches!(outcome, super::isolate::FontOutcome::Specimen(_)),
        "a glyf font still previews without a helper"
    );
    // A CFF font does not: nothing could stop it here.
    let cff = Arc::new(repeated_charstrings(&subroutine_chain(2, 2)));
    let missing = Helper::provided(Launcher::new("/nonexistent/helper", [] as [&str; 0]));
    assert!(matches!(
        block_on(load_font(missing, cff)),
        super::isolate::FontOutcome::NeedsHelper
    ));
    runtime.shutdown_background();
}

/// The files the reviewer's generators wrote (`split_dup.otf`, `split_fdarray.otf`,
/// `free_big.ttf`, `hub_8_14.db`, `wide_1_15_500.db`, `wide_1_15_2000.db`), taken from the
/// directory in `T3_REVIEW_INPUTS`: `cargo test -- --ignored the_reviewers_files`.
#[test]
#[ignore = "needs the reviewer's generated files in T3_REVIEW_INPUTS"]
fn the_reviewers_files_are_bounded_by_the_helper() {
    let dir =
        std::path::PathBuf::from(std::env::var_os("T3_REVIEW_INPUTS").expect("the directory"));
    let read = |name: &str| std::fs::read(dir.join(name)).expect("a generated file");
    for name in ["split_dup.otf", "split_fdarray.otf", "free_big.ttf"] {
        assert_font_is_killed_at_the_deadline(name, read(name));
        // The estimate, now matching ttf-parser, refuses each of them at once.
        let worker = Worker::new(launcher());
        let reply =
            block_on(worker.call(font_request(read(name), true), HANG_GUARD, wire::MAX_REPLY))
                .expect("answered, not killed");
        assert_eq!(
            wire::read_font_reply(&reply),
            Some(Err(Refusal::Damaged)),
            "{name}"
        );
    }
    for name in ["hub_8_14.db", "wide_1_15_500.db", "wide_1_15_2000.db"] {
        assert_sqlite_work_is_bounded(name, read(name));
    }
}
