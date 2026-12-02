//! Whether a browser still has its profile open (`browserRunning`).
//!
//! Ports `isSourceRunning` from `Sources.ts`. A lock that cannot be read counts as held: an
//! unknown owner is treated as a running browser rather than risking a half-written database.
use nix::{
    fcntl::{FcntlArg, fcntl},
    sys::signal::kill,
    unistd::Pid,
};
use std::{collections::BTreeSet, io, net::ToSocketAddrs, path::Path};

/// Only ESRCH proves a stale lock; permission and unknown failures may hide an active browser.
pub fn process_is_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return true;
    };
    !matches!(
        kill(Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

fn pid_of(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok().filter(|pid| *pid > 0)
}

/// `SingletonLock` is a symlink to `<host>-<pid>`.
pub fn chromium_lock_target_is_held(
    target: &str,
    current_host: &str,
    is_alive: &dyn Fn(u32) -> bool,
) -> bool {
    let Some(separator) = target.rfind('-').filter(|index| *index > 0) else {
        return true;
    };
    let Some(pid) = pid_of(&target[separator + 1..]) else {
        return true;
    };
    // Foreign-host PIDs may come from a shared home; never declare them stale here.
    if &target[..separator] != current_host {
        return true;
    }
    is_alive(pid)
}

/// Firefox's `lock` symlink targets `<address>:<pid>`, with a `+` before the pid when an fcntl
/// lock is also held.
pub fn firefox_lock_target_is_held(
    target: &str,
    local_addresses: &BTreeSet<String>,
    is_alive: &dyn Fn(u32) -> bool,
) -> bool {
    let Some(separator) = target.rfind(':') else {
        return true;
    };
    if !local_addresses.contains(&target[..separator]) {
        return true;
    }
    let pid_text = target[separator + 1..]
        .strip_prefix('+')
        .unwrap_or(&target[separator + 1..]);
    let Some(pid) = pid_of(pid_text) else {
        return true;
    };
    is_alive(pid)
}

pub fn chromium_singleton_is_held(root: &Path, current_host: &str) -> bool {
    match std::fs::read_link(root.join("SingletonLock")) {
        Ok(target) => {
            chromium_lock_target_is_held(&target.to_string_lossy(), current_host, &process_is_alive)
        }
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Firefox leaves `.parentlock` behind after exit; the lock, not the file, shows a live browser.
/// A read lock conflicts only with another process's write lock, and `F_GETLK` never takes it.
pub fn parent_lock_is_held(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return true;
    };
    let mut probe = nix::libc::flock {
        l_type: nix::libc::F_RDLCK as _,
        l_whence: nix::libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    match fcntl(&file, FcntlArg::F_GETLK(&mut probe)) {
        Ok(_) => probe.l_type != nix::libc::F_UNLCK as i16,
        // A probe that cannot run says nothing; the database copy copes with a live WAL.
        Err(_) => false,
    }
}

pub fn firefox_profile_is_held(directory: &Path, local_addresses: &BTreeSet<String>) -> bool {
    let symlink_held = std::fs::read_link(directory.join("lock")).is_ok_and(|target| {
        firefox_lock_target_is_held(
            &target.to_string_lossy(),
            local_addresses,
            &process_is_alive,
        )
    });
    symlink_held || parent_lock_is_held(&directory.join(".parentlock"))
}

pub fn hostname() -> String {
    nix::unistd::gethostname()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Interface addresses plus whatever the host name resolves to (Debian's 127.0.1.1 is only the
/// latter).
pub fn local_addresses() -> BTreeSet<String> {
    let mut addresses = BTreeSet::new();
    if let Ok(interfaces) = nix::ifaddrs::getifaddrs() {
        for interface in interfaces {
            let Some(address) = interface.address else {
                continue;
            };
            if let Some(v4) = address.as_sockaddr_in() {
                addresses.insert(v4.ip().to_string());
            } else if let Some(v6) = address.as_sockaddr_in6() {
                addresses.insert(v6.ip().to_string());
            }
        }
    }
    if let Ok(resolved) = (hostname().as_str(), 0).to_socket_addrs() {
        addresses.extend(resolved.map(|address| address.ip().to_string()));
    }
    addresses
}
