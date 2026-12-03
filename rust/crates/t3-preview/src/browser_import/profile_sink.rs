//! The destination: one profile of the preview browser, written by a short-lived headless
//! Chromium that owns that profile's directory alone.
//!
//! The server keeps each preview profile as a Chromium user-data directory under
//! `server-browser/profiles/<encodeURIComponent(id)>`. Writing the cookie database by hand would
//! have to track Chromium's schema and encryption; letting Chromium itself store the cookies
//! cannot go out of step with what Playwright later reads. The browser listens on a loopback
//! DevTools port it picks, is closed (which flushes the cookie store) when the import is done,
//! and is refused while another browser holds the profile.
use super::{
    cookies::{ImportedCookie, SameSite},
    importer::{CookieSink, SinkFailure, Target},
    lock,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use t3_process::{ProcessOptions, SpawnedProcess};
use tokio::{io::AsyncBufReadExt, net::TcpStream, sync::Mutex};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const LAUNCH_DEADLINE: Duration = Duration::from_secs(30);
const COMMAND_DEADLINE: Duration = Duration::from_secs(15);
const CLOSE_DEADLINE: Duration = Duration::from_secs(20);

/// `encodeURIComponent`, which names the profile directory on disk.
pub fn profile_directory_name(profile_id: &str) -> String {
    let mut out = String::new();
    for byte in profile_id.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    // The server escapes dots so these cannot name the profiles directory or its parent.
    if out == "." || out == ".." {
        out = out.replace('.', "%2E");
    }
    out
}

struct Session {
    profile_id: String,
    process: SpawnedProcess,
    socket: WebSocketStream<TcpStream>,
    next: u64,
}

pub struct ChromiumProfileSink {
    executable: PathBuf,
    profiles: PathBuf,
    sandbox: bool,
    session: Mutex<Option<Session>>,
}

impl ChromiumProfileSink {
    pub fn new(executable: PathBuf, profiles: PathBuf) -> Self {
        Self {
            executable,
            profiles,
            sandbox: true,
            session: Mutex::new(None),
        }
    }

    /// Only an explicit operator opt-out turns the sandbox off, as for the preview browser.
    #[must_use]
    pub fn without_sandbox(mut self) -> Self {
        self.sandbox = false;
        self
    }

    fn directory(&self, profile_id: &str) -> PathBuf {
        self.profiles.join(profile_directory_name(profile_id))
    }

    async fn launch(&self, profile_id: &str) -> Result<Session, SinkFailure> {
        let directory = self.directory(profile_id);
        // Another browser (the server's own preview) already holds the profile.
        if lock::chromium_singleton_is_held(&directory, &lock::hostname()) {
            return Err(SinkFailure);
        }
        tokio::fs::create_dir_all(&self.profiles)
            .await
            .map_err(|_| SinkFailure)?;
        let mut args: Vec<std::ffi::OsString> = vec![
            "--remote-debugging-port=0".into(),
            "--remote-debugging-address=127.0.0.1".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-gpu".into(),
            // Playwright's profile contexts store cookies with the basic (fixed key) store.
            "--password-store=basic".into(),
            "--use-mock-keychain".into(),
        ];
        if !self.sandbox {
            args.push("--no-sandbox".into());
        }
        let mut user_data = std::ffi::OsString::from("--user-data-dir=");
        user_data.push(&directory);
        args.push(user_data);
        args.push("about:blank".into());
        let mut options = ProcessOptions::new(self.executable.as_os_str());
        options.args = args;
        options.timeout = None;
        options.check_exit = false;
        let mut process = t3_process::spawn(&options).map_err(|_| SinkFailure)?;
        let url = tokio::time::timeout(LAUNCH_DEADLINE, devtools_url(&mut process))
            .await
            .ok()
            .flatten()
            .ok_or(SinkFailure)?;
        let address = url
            .strip_prefix("ws://127.0.0.1:")
            .and_then(|rest| rest.split('/').next())
            .ok_or(SinkFailure)?
            .to_owned();
        let stream = TcpStream::connect(format!("127.0.0.1:{address}"))
            .await
            .map_err(|_| SinkFailure)?;
        let (socket, _) = tokio_tungstenite::client_async(url, stream)
            .await
            .map_err(|_| SinkFailure)?;
        Ok(Session {
            profile_id: profile_id.to_owned(),
            process,
            socket,
            next: 0,
        })
    }
}

/// Chromium announces its DevTools address on stderr.
async fn devtools_url(process: &mut SpawnedProcess) -> Option<String> {
    let stderr = process.stderr.take()?;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    // Bounded: a browser that prints a lot without announcing itself is not going to.
    for _ in 0..200 {
        let line = lines.next_line().await.ok()??;
        if let Some(rest) = line.split("DevTools listening on ").nth(1) {
            return Some(rest.trim().to_owned());
        }
    }
    None
}

impl Session {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, SinkFailure> {
        self.next += 1;
        let id = self.next;
        let request = json!({ "id": id, "method": method, "params": params }).to_string();
        self.socket
            .send(Message::text(request))
            .await
            .map_err(|_| SinkFailure)?;
        tokio::time::timeout(COMMAND_DEADLINE, async {
            while let Some(message) = self.socket.next().await {
                let Message::Text(text) = message.map_err(|_| SinkFailure)? else {
                    continue;
                };
                let reply: Value = serde_json::from_str(text.as_str()).map_err(|_| SinkFailure)?;
                if reply["id"] == id {
                    return if reply.get("error").is_some() {
                        Err(SinkFailure)
                    } else {
                        Ok(reply["result"].clone())
                    };
                }
            }
            Err(SinkFailure)
        })
        .await
        .map_err(|_| SinkFailure)?
    }

    /// Closes the browser, which flushes the cookie store, then reaps it.
    async fn close(mut self) -> Result<(), SinkFailure> {
        let closed = self.call("Browser.close", json!({})).await;
        let exited = tokio::time::timeout(CLOSE_DEADLINE, self.process.wait()).await;
        match (closed, exited) {
            (Ok(_), Ok(Ok(_))) => Ok(()),
            _ => {
                let _ = self.process.terminate(Duration::from_secs(2)).await;
                Err(SinkFailure)
            }
        }
    }
}

fn cdp_cookie(cookie: &ImportedCookie) -> Value {
    let mut value = json!({
        "name": cookie.name,
        "value": cookie.value.expose(),
        "path": cookie.path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    match &cookie.domain {
        Some(domain) => value["domain"] = json!(domain),
        None => value["url"] = json!(cookie.url),
    }
    if let Some(expires) = cookie.expiration_date {
        value["expires"] = json!(expires);
    }
    match cookie.same_site {
        SameSite::NoRestriction => value["sameSite"] = json!("None"),
        SameSite::Lax => value["sameSite"] = json!("Lax"),
        SameSite::Strict => value["sameSite"] = json!("Strict"),
        SameSite::Unspecified => {}
    }
    value
}

#[async_trait]
impl CookieSink for ChromiumProfileSink {
    async fn prepare(&self, target: Target<'_>) -> Result<(), SinkFailure> {
        let directory = self.directory(target.profile_id());
        match target {
            Target::New(_) => {
                tokio::fs::create_dir_all(&self.profiles)
                    .await
                    .map_err(|_| SinkFailure)?;
                // `create_dir` fails when anything (a directory, a file, a symlink) is already
                // there, so the profile is new at the moment it is claimed.
                let mut builder = tokio::fs::DirBuilder::new();
                builder.mode(0o700);
                builder.create(&directory).await.map_err(|_| SinkFailure)
            }
            Target::Existing(_) => match tokio::fs::symlink_metadata(&directory).await {
                Ok(metadata) if metadata.is_dir() => Ok(()),
                // A symlink or a file in the profile's place is not a profile this can write to.
                Ok(_) => Err(SinkFailure),
                // Never opened yet: the browser creates the directory when it first runs.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(SinkFailure),
            },
        }
    }

    async fn abandon(&self, profile_id: &str) {
        // The directory was created for this import (`create_dir` in `prepare`), so what is in it
        // is what this sink's browser wrote. Removal does not follow symlinks inside it.
        let _ = tokio::fs::remove_dir_all(self.directory(profile_id)).await;
    }

    fn release_unused(&self, profile_id: &str) {
        // Only an empty directory: a browser this sink started may still be writing to it.
        let _ = std::fs::remove_dir(self.directory(profile_id));
    }

    async fn open(&self, profile_id: &str) -> Result<(), SinkFailure> {
        let mut guard = self.session.lock().await;
        if guard
            .as_ref()
            .is_none_or(|open| open.profile_id != profile_id)
        {
            if let Some(stale) = guard.take() {
                let _ = stale.close().await;
            }
            *guard = Some(self.launch(profile_id).await?);
        }
        Ok(())
    }

    async fn set(&self, profile_id: &str, cookie: &ImportedCookie) -> Result<(), SinkFailure> {
        let mut guard = self.session.lock().await;
        if guard
            .as_ref()
            .is_none_or(|open| open.profile_id != profile_id)
        {
            if let Some(stale) = guard.take() {
                let _ = stale.close().await;
            }
            *guard = Some(self.launch(profile_id).await?);
        }
        let session = guard.as_mut().ok_or(SinkFailure)?;
        session
            .call(
                "Storage.setCookies",
                json!({ "cookies": [cdp_cookie(cookie)] }),
            )
            .await
            .map(|_| ())
    }

    async fn finish(&self, profile_id: &str) {
        let mut guard = self.session.lock().await;
        if guard
            .as_ref()
            .is_some_and(|open| open.profile_id == profile_id)
            && let Some(session) = guard.take()
        {
            let _ = session.close().await;
        }
    }

    async fn flush(&self, profile_id: &str) -> Result<(), SinkFailure> {
        let mut guard = self.session.lock().await;
        match guard.take() {
            Some(session) if session.profile_id == profile_id => session.close().await,
            Some(other) => {
                *guard = Some(other);
                Err(SinkFailure)
            }
            None => Ok(()),
        }
    }
}

/// The profile directory a sink would use, for callers that check it is where they expect.
pub fn profile_path(profiles: &Path, profile_id: &str) -> PathBuf {
    profiles.join(profile_directory_name(profile_id))
}
