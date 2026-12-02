//! The guest page's network edge. The guest's per-share cookie is browser-managed: nothing here
//! sees, stores or sends it, and the invite credential is passed once to `redeem`.

use futures::future::LocalBoxFuture;
use serde_json::Value;
use t3_contracts::orchestration_v2::OrchestrationV2ThreadHistoryPage;

/// How the server (or the network) refused a guest request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestError {
    /// A terminal HTTP answer with the TS `{reason, message}` body. Retrying cannot help.
    Rejected {
        status: u16,
        reason: GuestFailure,
        message: String,
    },
    /// No answer, a dropped stream or a 5xx: the page reconnects.
    Network(String),
    /// A retryable HTTP answer (`429`, `503`, ...) that carried a `Retry-After` header.
    RetryAfter { millis: u64, message: String },
}

impl GuestError {
    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RetryAfter { millis, .. } => Some(*millis),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestFailure {
    Invalid,
    Inactive,
    Used,
    Busy,
    StalePage,
    Unavailable,
    Rejected,
    Empty,
    TooManyFiles,
    TooLarge,
    UnsupportedFile,
    FilesBusy,
    Unknown,
}

impl GuestFailure {
    pub fn from_reason(reason: &str) -> Self {
        match reason {
            "invalid" => Self::Invalid,
            "inactive" => Self::Inactive,
            "used" => Self::Used,
            "busy" => Self::Busy,
            "stale_page" => Self::StalePage,
            "unavailable" => Self::Unavailable,
            "rejected" => Self::Rejected,
            "empty" => Self::Empty,
            "too_many_files" => Self::TooManyFiles,
            "too_large" => Self::TooLarge,
            "unsupported_file" => Self::UnsupportedFile,
            "files_busy" => Self::FilesBusy,
            _ => Self::Unknown,
        }
    }
}

pub type GuestFuture<'a, T> = LocalBoxFuture<'a, Result<T, GuestError>>;

/// A file a guest attaches to a message: the bytes the page already holds.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestFile {
    pub name: String,
    /// The file's own type; empty when the platform has none.
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for GuestFile {
    /// Never the bytes, and never the name: both are the guest's.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFile")
            .field("size", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// One open `/api/guest/stream`. Dropping it releases the connection.
pub trait GuestStreamHandle {
    /// The next decoded `data:` JSON frame; `None` when the server closed the stream cleanly.
    fn next(&mut self) -> GuestFuture<'_, Option<Value>>;
}

pub trait GuestTransport {
    /// `POST /api/guest/redeem`. The response cookie stays with the browser.
    fn redeem(&self, credential: &str, name: &str) -> GuestFuture<'_, ()>;
    /// `GET /api/guest/session?share=` with the browser's cookie for that share.
    fn session(&self, share: &str) -> GuestFuture<'_, ()>;
    /// `GET /api/guest/stream?share=`.
    fn open_stream(&self, share: &str) -> GuestFuture<'_, Box<dyn GuestStreamHandle>>;
    /// `GET /api/guest/history?share=&cursor=`.
    fn history(
        &self,
        share: &str,
        cursor: &str,
    ) -> GuestFuture<'_, OrchestrationV2ThreadHistoryPage>;
    /// `GET /api/guest/command-output?share=&item=`.
    fn command_output(
        &self,
        share: &str,
        item: &str,
    ) -> GuestFuture<'_, Box<dyn GuestStreamHandle>>;
    /// `POST /api/guest/messages?share=` with `{shareId, text}`.
    fn submit(&self, share: &str, text: &str) -> GuestFuture<'_, ()>;
    /// `POST /api/guest/messages?share=` as form data: the text and each file as a `file` part.
    /// A transport that cannot send files answers a network error, which the guest sees as
    /// "Could not reach the server."
    fn submit_with_files(
        &self,
        share: &str,
        text: &str,
        files: Vec<GuestFile>,
    ) -> GuestFuture<'_, ()> {
        if files.is_empty() {
            return self.submit(share, text);
        }
        Box::pin(async {
            Err(GuestError::Network(
                "this transport cannot send files".into(),
            ))
        })
    }
    /// The absolute address of `path` (from [`super::http::requests`]) on the page's origin, for
    /// an image or a link the platform loads itself with the share's cookie. `None` when the
    /// transport has no address to give.
    fn resource_url(&self, _path: &str) -> Option<String> {
        None
    }
    /// The address a page frame loads an agent's HTML page from. A frame sends none of the page's
    /// cookies, so the address carries a grant for this share and item, which the server gives to
    /// a live session (`GET /api/guest/render-grant`). A transport that cannot ask has no frame
    /// to show.
    fn render_src(&self, _share: &str, _item: &str) -> GuestFuture<'_, String> {
        Box::pin(async {
            Err(GuestError::Network(
                "this transport cannot frame a page".into(),
            ))
        })
    }
    /// Reconnect backoff, supplied by the host so tests control time.
    fn sleep(&self, millis: u64) -> LocalBoxFuture<'_, ()>;
    /// Unit-interval sample `[0.0, 1.0)` for reconnect jitter; fakes keep the default.
    fn random(&self) -> f64 {
        0.5
    }
}
