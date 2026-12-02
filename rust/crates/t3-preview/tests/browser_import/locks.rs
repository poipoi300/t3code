//! A running browser blocks the import: held locks, stale locks and lock kinds.
use crate::support::*;
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader},
    os::unix::fs::symlink,
    process::{Child, Command, Stdio},
};
use t3_contracts::browser_import::{
    BrowserImportSourceId as Id, BrowserImportUnavailableReason as Unavailable,
};
use t3_preview::browser_import::{
    discovery::unavailable_reason,
    lock::{
        chromium_lock_target_is_held, firefox_lock_target_is_held, hostname, parent_lock_is_held,
        process_is_alive,
    },
    sources::definition,
};

fn state(home: &Home, id: Id) -> Option<Unavailable> {
    unavailable_reason(definition(id).expect("source"), &home.context())
}

/// A pid that is certainly not running: a reaped child.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().expect("spawn");
    let pid = child.id();
    child.wait().expect("wait");
    pid
}

#[test]
fn a_singleton_lock_held_by_a_live_process_on_this_host_blocks_chromium() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    symlink(
        format!("{}-{}", hostname(), std::process::id()),
        root.join("SingletonLock"),
    )
    .expect("lock");
    assert_eq!(state(&home, Id::Chrome), Some(Unavailable::BrowserRunning));
}

#[test]
fn a_stale_singleton_lock_does_not_block() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    symlink(
        format!("{}-{}", hostname(), dead_pid()),
        root.join("SingletonLock"),
    )
    .expect("lock");
    assert_eq!(state(&home, Id::Chrome), None);
}

#[test]
fn a_lock_from_another_host_or_with_an_unreadable_target_counts_as_held() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    symlink(
        format!("elsewhere-{}", dead_pid()),
        root.join("SingletonLock"),
    )
    .expect("lock");
    assert_eq!(state(&home, Id::Chrome), Some(Unavailable::BrowserRunning));
    std::fs::remove_file(root.join("SingletonLock")).expect("rm");
    symlink("garbage", root.join("SingletonLock")).expect("lock");
    assert_eq!(state(&home, Id::Chrome), Some(Unavailable::BrowserRunning));
    // A lock that is not a symlink cannot be read as one, so it is not assumed stale either.
    std::fs::remove_file(root.join("SingletonLock")).expect("rm");
    write(&root.join("SingletonLock"), "regular");
    assert_eq!(state(&home, Id::Chrome), Some(Unavailable::BrowserRunning));
}

#[test]
fn chromium_lock_target_parsing_is_exact() {
    let alive = |pid: u32| pid == 42;
    assert!(chromium_lock_target_is_held("host-42", "host", &alive));
    assert!(!chromium_lock_target_is_held("host-43", "host", &alive));
    assert!(
        chromium_lock_target_is_held("other-43", "host", &alive),
        "foreign host"
    );
    assert!(
        chromium_lock_target_is_held("host-4x", "host", &alive),
        "not a pid"
    );
    assert!(
        chromium_lock_target_is_held("host-0", "host", &alive),
        "pid zero"
    );
    assert!(
        chromium_lock_target_is_held("-42", "host", &alive),
        "no host"
    );
    assert!(
        chromium_lock_target_is_held("host", "host", &alive),
        "no pid"
    );
    assert!(
        chromium_lock_target_is_held("my-host-42", "my-host", &alive),
        "hyphenated host"
    );
    assert!(!chromium_lock_target_is_held(
        "my-host-7",
        "my-host",
        &alive
    ));
}

#[test]
fn firefox_lock_target_parsing_is_exact() {
    let alive = |pid: u32| pid == 42;
    let local: BTreeSet<String> = ["127.0.0.1".to_owned(), "10.0.0.5".to_owned()].into();
    assert!(firefox_lock_target_is_held("127.0.0.1:42", &local, &alive));
    assert!(
        firefox_lock_target_is_held("127.0.0.1:+42", &local, &alive),
        "fcntl marker"
    );
    assert!(!firefox_lock_target_is_held("127.0.0.1:43", &local, &alive));
    assert!(
        firefox_lock_target_is_held("192.168.9.9:43", &local, &alive),
        "foreign address"
    );
    assert!(firefox_lock_target_is_held("127.0.0.1:x", &local, &alive));
    assert!(firefox_lock_target_is_held("nolock", &local, &alive));
}

#[test]
fn only_a_missing_process_is_stale() {
    assert!(process_is_alive(std::process::id()));
    assert!(!process_is_alive(dead_pid()));
    assert!(
        process_is_alive(u32::MAX),
        "an unrepresentable pid is not proof of a stale lock"
    );
    // pid 1 belongs to another user: signalling it is refused, which still means alive.
    assert!(process_is_alive(1));
}

#[test]
fn a_firefox_symlink_lock_to_a_live_local_process_blocks() {
    let home = Home::new();
    let root = firefox_tree(&home, &[("p.default", "p", vec![])]);
    symlink(
        format!("127.0.0.1:+{}", std::process::id()),
        root.join("p.default/lock"),
    )
    .expect("lock");
    assert_eq!(state(&home, Id::Firefox), Some(Unavailable::BrowserRunning));
    std::fs::remove_file(root.join("p.default/lock")).expect("rm");
    symlink(
        format!("127.0.0.1:+{}", dead_pid()),
        root.join("p.default/lock"),
    )
    .expect("lock");
    assert_eq!(state(&home, Id::Firefox), None);
}

/// Holds a POSIX (fcntl) write lock on `path` from another process until killed.
fn hold_fcntl_lock(path: &std::path::Path) -> Child {
    let mut child = Command::new("python3")
        .args([
            "-I",
            "-c",
            "import fcntl,os,sys,time\nfd=os.open(sys.argv[1],os.O_WRONLY)\nfcntl.lockf(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)\nprint('locked',flush=True)\ntime.sleep(60)",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3");
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().expect("stdout"))
        .read_line(&mut line)
        .expect("ready");
    assert_eq!(line.trim(), "locked");
    child
}

#[test]
fn an_fcntl_locked_parentlock_blocks_firefox_and_an_unlocked_one_does_not() {
    let home = Home::new();
    let root = firefox_tree(&home, &[("p.default", "p", vec![])]);
    let parentlock = root.join("p.default/.parentlock");
    write(&parentlock, "");
    assert!(!parent_lock_is_held(&parentlock), "left behind after exit");
    assert_eq!(state(&home, Id::Firefox), None);

    let mut holder = hold_fcntl_lock(&parentlock);
    let held = parent_lock_is_held(&parentlock);
    let blocked = state(&home, Id::Firefox);
    holder.kill().expect("kill holder");
    holder.wait().expect("reap");
    assert!(held, "the probe saw the other process's lock");
    assert_eq!(blocked, Some(Unavailable::BrowserRunning));
    assert!(
        !parent_lock_is_held(&parentlock),
        "released when the holder exited"
    );
}

#[test]
fn a_missing_or_non_file_parentlock_is_not_held() {
    let home = Home::new();
    assert!(!parent_lock_is_held(&home.outside().join("nope")));
    assert!(!parent_lock_is_held(&home.outside()), "a directory");
}
