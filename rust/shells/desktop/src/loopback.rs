//! Receives one OAuth return on `127.0.0.1` (RFC 8252 section 7.3).
//!
//! Only the request that carries this sign-in's `state` is the return: anything else (a favicon,
//! a browser's spare connection, another program) is answered and the wait goes on. The listener
//! closes on the return, at the deadline, or when [`Serving`] is closed or dropped. Nothing of a
//! request is logged or echoed: the return carries the authorization code.

use std::{cell::Cell, future::Future, time::Duration};

use futures::channel::oneshot;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

/// The path of the loopback redirect URI (`connectLoopbackRedirectUri`).
pub const CALLBACK_PATH: &str = "/callback";
/// Browsers send every cookie of `127.0.0.1` to every port, so a head can be large.
const MAX_REQUEST_BYTES: usize = 32 * 1024;
const MAX_CONNECTIONS: usize = 8;
/// How long one connection has to send its request and take the answer.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

const RECEIVED: &str = "<!doctype html><meta charset=\"utf-8\"><title>T3 Code</title>\
<p>T3 Code received the sign-in. You can close this tab and return to the app.</p>";

#[derive(Debug, thiserror::Error)]
pub enum ReturnError {
    #[error("no sign-in came back in time")]
    TimedOut,
    #[error("the wait for the sign-in was stopped")]
    Stopped,
    #[error("the sign-in return address failed")]
    Listen(#[source] std::io::Error),
}

/// A bound return address that is not accepting yet.
pub struct Bound {
    listener: std::net::TcpListener,
    port: u16,
}

/// Binds `127.0.0.1:port`; port 0 takes any free one.
pub fn bind(port: u16) -> std::io::Result<Bound> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok(Bound { listener, port })
}

impl Bound {
    pub fn return_to(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// Waits, on a thread of its own, for the return whose `state` is `state`. The future yields
    /// the URL the browser was sent to; the address is closed by then.
    pub fn serve(
        self,
        state: String,
        wait: Duration,
    ) -> std::io::Result<(
        Serving,
        impl Future<Output = Result<String, ReturnError>> + use<>,
    )> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let (stop, stopped) = oneshot::channel::<()>();
        let (sender, received) = oneshot::channel();
        let Bound { listener, port } = self;
        let thread = std::thread::Builder::new()
            .name("t3-connect-return".into())
            .spawn(move || {
                let result = runtime.block_on(async {
                    let listener = TcpListener::from_std(listener).map_err(ReturnError::Listen)?;
                    tokio::select! {
                        result = tokio::time::timeout(wait, receive(listener, port, state)) => {
                            result.unwrap_or(Err(ReturnError::TimedOut))
                        }
                        _ = stopped => Err(ReturnError::Stopped),
                    }
                });
                // Every socket is closed before anybody hears the result.
                drop(runtime);
                let _ = sender.send(result);
            })?;
        let serving = Serving {
            stop: Cell::new(Some(stop)),
            thread: Cell::new(Some(thread)),
        };
        Ok((serving, async move {
            received.await.unwrap_or(Err(ReturnError::Stopped))
        }))
    }
}

/// The thread that accepts. Closing it frees the port before returning.
pub struct Serving {
    stop: Cell<Option<oneshot::Sender<()>>>,
    thread: Cell<Option<std::thread::JoinHandle<()>>>,
}

impl Serving {
    pub fn close(&self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // A panic there already ended the wait; there is nothing to add.
            let _ = thread.join();
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.close();
    }
}

async fn receive(listener: TcpListener, port: u16, state: String) -> Result<String, ReturnError> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = accepted.map_err(ReturnError::Listen)?;
                connections.spawn(read_return(stream, port, state.clone()));
            }
            Some(read) = connections.join_next() => {
                let Ok(Some((callback, mut stream))) = read else {
                    continue;
                };
                // One return only: nothing else is accepted from here on.
                drop(listener);
                let _ = tokio::time::timeout(
                    CONNECTION_TIMEOUT,
                    respond(&mut stream, "200 OK", RECEIVED),
                )
                .await;
                return Ok(callback);
            }
        }
    }
}

/// Reads one request. The return comes back with its connection still to be answered; any other
/// request is answered here.
async fn read_return(
    mut stream: TcpStream,
    port: u16,
    state: String,
) -> Option<(String, TcpStream)> {
    tokio::time::timeout(CONNECTION_TIMEOUT, async move {
        let mut head = Vec::new();
        let mut chunk = [0_u8; 2048];
        while !head.windows(4).any(|end| end == b"\r\n\r\n") {
            if head.len() >= MAX_REQUEST_BYTES {
                respond(&mut stream, "431 Request Header Fields Too Large", "").await;
                return None;
            }
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            head.extend_from_slice(&chunk[..read]);
        }
        match callback_url(&head, port, &state) {
            Ok(callback) => Some((callback, stream)),
            Err(status) => {
                respond(&mut stream, status, "").await;
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// The URL of the return in a request head, or the status that refuses the request.
fn callback_url(head: &[u8], port: u16, state: &str) -> Result<String, &'static str> {
    const BAD: &str = "400 Bad Request";
    let line = head.split(|byte| *byte == b'\r').next().ok_or(BAD)?;
    let mut parts = std::str::from_utf8(line).map_err(|_| BAD)?.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BAD);
    };
    if !version.starts_with("HTTP/1.") {
        return Err(BAD);
    }
    if method != "GET" {
        return Err("405 Method Not Allowed");
    }
    if target.split('?').next() != Some(CALLBACK_PATH) {
        return Err("404 Not Found");
    }
    let url = url::Url::parse(&format!("http://127.0.0.1:{port}{target}")).map_err(|_| BAD)?;
    if !url
        .query_pairs()
        .any(|(key, value)| key == "state" && value == state)
    {
        return Err(BAD);
    }
    Ok(url.into())
}

/// A failure to answer changes nothing: the connection is closed either way.
async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}
