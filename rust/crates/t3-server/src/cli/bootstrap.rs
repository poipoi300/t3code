//! One newline-delimited desktop envelope. Diagnostics never include the input or decoder error.
use t3_contracts::desktop_bootstrap::DesktopBackendBootstrap;

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("Failed to open bootstrap input stream for file descriptor {0}.")]
    Open(i64),
    #[error("Failed to read bootstrap envelope from file descriptor {0}.")]
    Read(i64),
    #[error("Failed to decode bootstrap envelope from file descriptor {0}.")]
    Decode(i64),
    #[error(
        "Failed to open bootstrap input stream for file descriptor {0}: bootstrap fd not supported on this platform yet."
    )]
    Unsupported(i64),
}

/// The one Windows module that allows `unsafe`: it maps the inherited CRT descriptor to a handle.
/// It needs the UCRT (`_get_osfhandle`, the thread-local invalid-parameter handler), which only the
/// MSVC targets link; `windows-gnu` keeps the unsupported error.
#[cfg(all(windows, target_env = "msvc"))]
#[allow(unsafe_code)]
mod windows;

/// The envelope is a few hundred bytes; a longer line is not one.
#[cfg(any(unix, all(windows, target_env = "msvc")))]
const MAX_ENVELOPE_BYTES: usize = 1 << 20;

#[cfg(not(any(unix, all(windows, target_env = "msvc"))))]
pub(crate) fn read(fd: i64) -> Result<Option<DesktopBackendBootstrap>, BootstrapError> {
    Err(BootstrapError::Unsupported(fd))
}

#[cfg(all(windows, target_env = "msvc"))]
pub(crate) fn read(fd: i64) -> Result<Option<DesktopBackendBootstrap>, BootstrapError> {
    use std::time::Duration;
    use windows::Failure;

    match windows::read_first_line(fd, Duration::from_secs(1), MAX_ENVELOPE_BYTES) {
        Ok(Some(line)) => decode(fd, &line).map(Some),
        Ok(None) => Ok(None),
        Err(Failure::Read) => Err(BootstrapError::Read(fd)),
        Err(Failure::Open | Failure::UnsupportedHandle) => Err(BootstrapError::Open(fd)),
    }
}

/// The envelope on the first line, validated. The decoder's error is dropped: it can quote input.
#[cfg(any(unix, all(windows, target_env = "msvc")))]
fn decode(fd: i64, line: &[u8]) -> Result<DesktopBackendBootstrap, BootstrapError> {
    let envelope: DesktopBackendBootstrap =
        serde_json::from_slice(line).map_err(|_| BootstrapError::Decode(fd))?;
    if envelope.port == 0
        || envelope.tailscale_serve_port == 0
        || [
            envelope.desktop_telemetry_fd,
            envelope.desktop_telemetry_control_fd,
            envelope.desktop_browser_fd,
            envelope.desktop_browser_control_fd,
        ]
        .contains(&Some(0))
    {
        return Err(BootstrapError::Decode(fd));
    }
    Ok(envelope)
}

/// The environment switch with which a desktop parent asks the server to exit once the parent's end
/// of the descriptor closes. Unix only: on Windows the parent's kill-on-close job object ends the
/// server with it (`t3-process`). The variable stays in the process environment (changing it is
/// `unsafe`), so a nested `t3 serve --bootstrap-fd 0` with a piped stdin would arm it too. Only a parent that keeps the pipe open sets it (the Rust desktop's
/// supervisor does; Electron's stream ends after the line, which must not stop the server).
pub(crate) const EXIT_ON_PARENT_CLOSE_ENV: &str = "T3CODE_DESKTOP_EXIT_ON_STDIN_CLOSE";

#[cfg(unix)]
static PARENT_PIPE: std::sync::Mutex<Option<filedescriptor::FileDescriptor>> =
    std::sync::Mutex::new(None);

/// Duplicates the descriptor the envelope came from, to watch it later (`exit_when_parent_closes`).
/// Only stdin can be watched: that is the descriptor a supervisor holds open.
#[cfg(unix)]
pub(crate) fn keep_parent_pipe(fd: i64) {
    use std::os::fd::{AsRawFd, RawFd};
    struct Inherited(RawFd);
    impl AsRawFd for Inherited {
        fn as_raw_fd(&self) -> RawFd {
            self.0
        }
    }
    let Ok(raw) = RawFd::try_from(fd) else {
        return;
    };
    if let (Ok(pipe), Ok(mut slot)) = (
        filedescriptor::FileDescriptor::dup(&Inherited(raw)),
        PARENT_PIPE.lock(),
    ) {
        *slot = Some(pipe);
    }
}

#[cfg(not(unix))]
pub(crate) fn keep_parent_pipe(_fd: i64) {}

/// Runs `on_close` once the watched pipe reaches end of stream or fails, which is what the
/// parent's death does to its end. A parent killed by a signal cannot clean up after itself.
#[cfg(unix)]
pub(crate) fn exit_when_parent_closes(on_close: impl FnOnce() + Send + 'static) {
    use filedescriptor::{POLLIN, poll, pollfd};
    use std::{io::Read, os::fd::AsRawFd};
    let Some(mut pipe) = PARENT_PIPE.lock().ok().and_then(|mut slot| slot.take()) else {
        return;
    };
    // A thread, not a runtime task: a blocked read must not hold the runtime's shutdown.
    std::thread::spawn(move || {
        let mut sink = [0u8; 512];
        loop {
            let mut interest = [pollfd {
                fd: pipe.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            }];
            match poll(&mut interest, None) {
                Ok(_) => {}
                Err(filedescriptor::Error::Poll(error))
                    if error.kind() == std::io::ErrorKind::Interrupted =>
                {
                    continue;
                }
                Err(_) => break,
            }
            match pipe.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => break,
            }
        }
        on_close();
    });
}

#[cfg(not(unix))]
pub(crate) fn exit_when_parent_closes(_on_close: impl FnOnce() + Send + 'static) {}

#[cfg(unix)]
pub(crate) fn read(fd: i64) -> Result<Option<DesktopBackendBootstrap>, BootstrapError> {
    use filedescriptor::{FileDescriptor, POLLIN, poll, pollfd};
    use std::{
        io::{ErrorKind, Read},
        os::fd::{AsRawFd, RawFd},
        time::{Duration, Instant},
    };

    // dup validates the externally supplied number and owns only the duplicate.
    // Reopening /proc/self/fd cannot duplicate an Electron socketpair on Linux.
    struct Inherited(RawFd);
    impl AsRawFd for Inherited {
        fn as_raw_fd(&self) -> RawFd {
            self.0
        }
    }
    let Ok(raw) = RawFd::try_from(fd) else {
        return Ok(None);
    };
    // The parent clears CLOEXEC to deliver this descriptor. Do not pass it on to
    // provider processes, even when the envelope is incomplete or malformed.
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    match fcntl(raw, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)) {
        Ok(_) => {}
        Err(nix::errno::Errno::EBADF) => return Ok(None),
        Err(_) => return Err(BootstrapError::Open(fd)),
    }
    let mut input = match FileDescriptor::dup(&Inherited(raw)) {
        Ok(file) => file,
        Err(filedescriptor::Error::Dup { source, .. })
            if source.raw_os_error() == Some(rustix::io::Errno::BADF.raw_os_error()) =>
        {
            return Ok(None);
        }
        Err(_) => return Err(BootstrapError::Open(fd)),
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        let mut interest = [pollfd {
            fd: input.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];
        match poll(&mut interest, Some(remaining)) {
            Ok(0) => return Ok(None),
            Err(filedescriptor::Error::Poll(e)) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(BootstrapError::Read(fd)),
            Ok(_) => {}
        }
        let count = match input.read(&mut chunk) {
            Ok(count) => count,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(_) => return Err(BootstrapError::Read(fd)),
        };
        if count == 0 && line.is_empty() {
            return Ok(None);
        }
        let end = chunk[..count]
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'));
        line.extend_from_slice(&chunk[..end.unwrap_or(count)]);
        if line.len() > MAX_ENVELOPE_BYTES {
            return Err(BootstrapError::Read(fd));
        }
        if count == 0 || end.is_some() {
            break;
        }
    }
    decode(fd, &line).map(Some)
}

/// Duplicates an inherited Node IPC socketpair (`NODE_CHANNEL_FD`), sets `FD_CLOEXEC` so child
/// processes never inherit it, and verifies that it is a Unix domain socket.
#[cfg(unix)]
pub fn open_inherited_node_ipc_stream(
    raw_fd_str: &str,
) -> Result<Option<tokio::net::UnixStream>, &'static str> {
    use filedescriptor::FileDescriptor;
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::os::fd::{AsFd, AsRawFd, RawFd};

    struct Inherited(RawFd);
    impl AsRawFd for Inherited {
        fn as_raw_fd(&self) -> RawFd {
            self.0
        }
    }

    let raw: RawFd = raw_fd_str
        .trim()
        .parse()
        .map_err(|_| "IPC message is malformed.")?;
    if raw < 3 {
        return Err("IPC message is malformed.");
    }
    let duped = match FileDescriptor::dup(&Inherited(raw)) {
        Ok(fd) => fd,
        Err(filedescriptor::Error::Dup { source, .. })
            if source.raw_os_error() == Some(rustix::io::Errno::BADF.raw_os_error()) =>
        {
            return Ok(None);
        }
        Err(_) => return Err("IPC transport failed."),
    };
    let stat = nix::sys::stat::fstat(duped.as_raw_fd()).map_err(|_| "IPC message is malformed.")?;
    if (stat.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFSOCK {
        return Err("IPC message is malformed.");
    }
    let sock_type =
        nix::sys::socket::getsockopt(&duped.as_fd(), nix::sys::socket::sockopt::SockType)
            .map_err(|_| "IPC message is malformed.")?;
    if sock_type != nix::sys::socket::SockType::Stream {
        return Err("IPC message is malformed.");
    }
    if nix::sys::socket::getsockname::<nix::sys::socket::UnixAddr>(duped.as_raw_fd()).is_err() {
        return Err("IPC message is malformed.");
    }
    match fcntl(raw, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)) {
        Ok(_) => {}
        Err(nix::errno::Errno::EBADF) => return Ok(None),
        Err(_) => return Err("IPC transport failed."),
    }
    let owned = duped
        .as_fd()
        .try_clone_to_owned()
        .map_err(|_| "IPC transport failed.")?;
    let std_stream = std::os::unix::net::UnixStream::from(owned);
    std_stream
        .set_nonblocking(true)
        .map_err(|_| "IPC transport failed.")?;
    tokio::net::UnixStream::from_std(std_stream)
        .map(Some)
        .map_err(|_| "IPC transport failed.")
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        os::{fd::AsRawFd, unix::net::UnixStream},
        time::{Duration, Instant},
    };

    const FIXTURE: &str = r#"{"mode":"desktop","noBrowser":true,"port":3773,"host":"127.0.0.1","desktopBootstrapToken":"private-fixture","tailscaleServeEnabled":false,"tailscaleServePort":443}"#;

    /// `read` takes a descriptor number; keep the reading end alive for the whole test.
    fn pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap()
    }

    #[test]
    fn a_complete_line_decodes_without_waiting_for_eof() {
        let (mut writer, reader) = pair();
        writeln!(writer, "{FIXTURE}").unwrap();
        let started = Instant::now();
        let envelope = read(i64::from(reader.as_raw_fd())).unwrap().unwrap();
        assert_eq!(envelope.port, 3773);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn crlf_and_an_unterminated_final_line_at_eof_both_decode() {
        let (mut writer, reader) = pair();
        write!(writer, "{FIXTURE}\r\n").unwrap();
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_some());
        let (mut writer, reader) = pair();
        write!(writer, "{FIXTURE}").unwrap();
        drop(writer);
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_some());
    }

    #[test]
    fn eof_without_data_and_an_open_silent_writer_yield_no_envelope() {
        let (writer, reader) = pair();
        drop(writer);
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_none());
        let (_writer, reader) = pair();
        let started = Instant::now();
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_none());
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    #[test]
    fn a_partial_line_with_the_writer_still_open_times_out_without_an_error() {
        let (mut writer, reader) = pair();
        write!(writer, "{{\"mode\":\"desk").unwrap();
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_none());
    }

    #[test]
    fn a_lone_carriage_return_ends_the_line() {
        let (mut writer, reader) = pair();
        write!(writer, "{FIXTURE}\r").unwrap();
        assert!(read(i64::from(reader.as_raw_fd())).unwrap().is_some());
    }

    #[test]
    fn an_oversized_line_is_a_read_error_without_the_payload() {
        let (mut writer, reader) = pair();
        let big = "x".repeat(MAX_ENVELOPE_BYTES + 8192);
        let feeder = std::thread::spawn(move || {
            let _ = writer.write_all(big.as_bytes());
        });
        let error = read(i64::from(reader.as_raw_fd())).unwrap_err();
        assert!(matches!(error, BootstrapError::Read(_)));
        drop(reader);
        feeder.join().unwrap();
    }

    #[test]
    fn zero_telemetry_and_browser_descriptors_are_rejected() {
        for key in [
            "desktopTelemetryFd",
            "desktopTelemetryControlFd",
            "desktopBrowserFd",
            "desktopBrowserControlFd",
        ] {
            let line = FIXTURE.replace('}', &format!(",\"{key}\":0}}"));
            let (mut writer, reader) = pair();
            writeln!(writer, "{line}").unwrap();
            assert!(matches!(
                read(i64::from(reader.as_raw_fd())),
                Err(BootstrapError::Decode(_))
            ));
        }
    }

    #[test]
    fn the_inherited_descriptor_is_not_passed_on_to_children() {
        let (mut writer, reader) = pair();
        writeln!(writer, "{FIXTURE}").unwrap();
        let fd = reader.as_raw_fd();
        read(i64::from(fd)).unwrap().unwrap();
        let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert!(flags & nix::fcntl::FdFlag::FD_CLOEXEC.bits() != 0);
    }

    #[test]
    fn closed_and_out_of_range_descriptors_are_no_envelope() {
        assert!(read(999_999).unwrap().is_none());
        assert!(read(-1).unwrap().is_none());
        assert!(read(i64::MAX).unwrap().is_none());
    }

    #[test]
    fn malformed_and_zero_port_envelopes_fail_without_echoing_the_payload() {
        for line in [
            "not json".to_owned(),
            String::new(),
            FIXTURE.replace("3773", "0"),
            FIXTURE.replace("443", "0"),
        ] {
            let (mut writer, reader) = pair();
            writeln!(writer, "{line}").unwrap();
            let error = read(i64::from(reader.as_raw_fd())).unwrap_err();
            let text = format!("{error} {error:?}");
            assert!(matches!(error, BootstrapError::Decode(_)));
            assert!(!text.contains("private-fixture") && !text.contains("not json"));
        }
    }

    #[tokio::test]
    async fn inherited_node_ipc_stream_requires_socket_above_stdio_and_sets_cloexec() {
        for invalid in ["", "abc", "-1", "0", "1", "2"] {
            assert!(
                open_inherited_node_ipc_stream(invalid).is_err(),
                "must reject {invalid:?}"
            );
        }
        assert!(open_inherited_node_ipc_stream("999999").unwrap().is_none());

        let temp_file = tempfile::NamedTempFile::new().unwrap();
        let raw_file_fd = temp_file.as_file().as_raw_fd();
        nix::fcntl::fcntl(
            raw_file_fd,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
        )
        .unwrap();
        assert_eq!(
            open_inherited_node_ipc_stream(&raw_file_fd.to_string()).unwrap_err(),
            "IPC message is malformed.",
            "regular file fd must be rejected by S_IFSOCK"
        );
        let file_flags = nix::fcntl::fcntl(raw_file_fd, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_eq!(
            file_flags & nix::fcntl::FdFlag::FD_CLOEXEC.bits(),
            0,
            "rejected non-socket fd must not have its FD_CLOEXEC mutated"
        );

        let (dgram_a, _dgram_b) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let raw_dgram_fd = dgram_a.as_raw_fd();
        nix::fcntl::fcntl(
            raw_dgram_fd,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
        )
        .unwrap();
        assert_eq!(
            open_inherited_node_ipc_stream(&raw_dgram_fd.to_string()).unwrap_err(),
            "IPC message is malformed.",
            "SOCK_DGRAM unix socket must be rejected"
        );
        let dgram_flags = nix::fcntl::fcntl(raw_dgram_fd, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_eq!(
            dgram_flags & nix::fcntl::FdFlag::FD_CLOEXEC.bits(),
            0,
            "rejected datagram socket fd must not have its FD_CLOEXEC mutated"
        );

        let tcp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let raw_tcp_fd = tcp_listener.as_raw_fd();
        nix::fcntl::fcntl(
            raw_tcp_fd,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
        )
        .unwrap();
        assert_eq!(
            open_inherited_node_ipc_stream(&raw_tcp_fd.to_string()).unwrap_err(),
            "IPC message is malformed.",
            "AF_INET socket must be rejected"
        );
        let tcp_flags = nix::fcntl::fcntl(raw_tcp_fd, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_eq!(
            tcp_flags & nix::fcntl::FdFlag::FD_CLOEXEC.bits(),
            0,
            "rejected TCP socket fd must not have its FD_CLOEXEC mutated"
        );

        let (pipe_r, _pipe_w) = nix::unistd::pipe().unwrap();
        let pipe_fd = pipe_r.as_raw_fd().to_string();
        assert_eq!(
            open_inherited_node_ipc_stream(&pipe_fd).unwrap_err(),
            "IPC message is malformed.",
            "pipe fd must be rejected by S_IFSOCK"
        );

        let (_writer, reader) = pair();
        let raw_fd = reader.as_raw_fd();
        nix::fcntl::fcntl(
            raw_fd,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
        )
        .unwrap();
        let stream = open_inherited_node_ipc_stream(&raw_fd.to_string())
            .unwrap()
            .expect("valid socketpair fd");
        let flags = nix::fcntl::fcntl(raw_fd, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert!(
            flags & nix::fcntl::FdFlag::FD_CLOEXEC.bits() != 0,
            "FD_CLOEXEC must be set on inherited NODE_CHANNEL_FD"
        );
        drop(stream);
    }
}
