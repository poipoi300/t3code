//! The guest cookie is accepted only by these routes. No owner authentication fallback.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json, Router, body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures::StreamExt;
use t3_cloud::{Error, Secret, guest::GuestFailure, http::Sensitive};
use t3_contracts::{
    base_schemas::{GuestShareId, ThreadId, TurnItemId},
    guest_share::{
        GUEST_ROUTE_PREFIX, GUEST_SHARE_PARAM, GUEST_SHARE_TTL_MS, GuestRedeemRequest,
        GuestSubmitRequest,
    },
};
#[cfg(feature = "workspace")]
use t3_contracts::{
    chat_attachment::{ChatAttachment, PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES},
    guest_share::{GUEST_ATTACHMENT_ROUTE, GUEST_MEDIA_ROUTE, GUEST_RENDER_ROUTE},
};

use crate::{adapters::guest::GuestAdapter, services::ServiceRegistry};

mod upload;
pub(crate) use upload::STAGING_DIRECTORY;

/// Where a guest page asks for the grant its page frame loads under (`render` explains).
#[cfg(feature = "workspace")]
const GUEST_RENDER_GRANT_ROUTE: &str = "/api/guest/render-grant";
/// The address parameter that carries that grant.
#[cfg(feature = "workspace")]
const GUEST_RENDER_GRANT_PARAM: &str = "grant";

pub fn routes(router: Router<Arc<ServiceRegistry>>) -> Router<Arc<ServiceRegistry>> {
    #[cfg(feature = "workspace")]
    let router = router
        .route(GUEST_ATTACHMENT_ROUTE, get(attachment))
        .route(GUEST_MEDIA_ROUTE, get(media))
        .route(GUEST_RENDER_ROUTE, get(render))
        .route(GUEST_RENDER_GRANT_ROUTE, get(render_grant));
    router
        .route("/api/guest/redeem", post(redeem))
        .route("/api/guest/session", get(session))
        .route("/api/guest/stream", get(stream))
        .route("/api/guest/item", get(item))
        .route("/api/guest/history", get(history))
        .route("/api/guest/messages", post(submit))
        .route("/api/guest/command-output", get(command_output))
}

fn denied(reason: GuestFailure) -> Error {
    Error::Guest(reason)
}

fn error_response(error: Error) -> Response {
    use GuestFailure::*;
    let Error::Guest(reason) = error else {
        return error_response(denied(Rejected));
    };
    let (status, reason, message) = match reason {
        Invalid => (403, "invalid", "This guest link is not valid."),
        Inactive => (403, "inactive", "This guest link is no longer active."),
        Used => (409, "used", "This guest link was already used."),
        Busy => (
            409,
            "busy",
            "Wait for the owner to answer your earlier messages.",
        ),
        StalePage => (
            409,
            "stale_page",
            "This page is for an older guest link. Reload it to continue.",
        ),
        Unavailable => (403, "unavailable", "This item is not available."),
        Rejected => (409, "rejected", "The owner's server rejected this request."),
        Empty => (400, "empty", "Write a message or attach a file."),
        TooManyFiles => (400, "too_many_files", "Attach up to 4 files to a message."),
        TooLarge => (
            400,
            "too_large",
            "Attached files can total up to 10 MB per message.",
        ),
        UnsupportedFile => (
            400,
            "unsupported_file",
            "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP.",
        ),
        FilesBusy => (
            409,
            "files_busy",
            "Wait for the owner to answer your earlier messages before you attach more files.",
        ),
    };
    uncached(
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(serde_json::json!({"reason": reason, "message": message})),
        )
            .into_response(),
    )
}

fn uncached(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn bad_request() -> Response {
    uncached(
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "reason": "invalid", "message": "The request was not valid."
            })),
        )
            .into_response(),
    )
}

fn param(request: &Request, key: &str) -> Option<String> {
    url::form_urlencoded::parse(request.uri().query()?.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn cookie_name(share: &GuestShareId) -> String {
    format!("t3_guest_{}", share.0)
}

fn share_cookie(headers: &HeaderMap, share: &GuestShareId) -> Option<Secret> {
    let name = cookie_name(share);
    let token = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|cookie| cookie.to_str().ok())
        .flat_map(|cookie| cookie.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find_map(|(key, value)| (key == name && !value.is_empty()).then_some(value))?;
    Some(Secret::new(token))
}

fn credential(request: &Request) -> Result<(GuestShareId, Secret), Error> {
    let share = param(request, GUEST_SHARE_PARAM)
        .map(GuestShareId)
        .ok_or(denied(GuestFailure::Invalid))?;
    let token = share_cookie(request.headers(), &share).ok_or(denied(GuestFailure::Invalid))?;
    Ok((share, token))
}

async fn authorize(
    services: &ServiceRegistry,
    credential: Result<(GuestShareId, Secret), Error>,
) -> Result<(Arc<GuestAdapter>, Secret, ThreadId), Error> {
    let (share, token) = credential?;
    let adapter =
        GuestAdapter::from_domains(&services.domains).ok_or(denied(GuestFailure::Inactive))?;
    let thread = adapter.sharing.thread_for_session(&token, &share).await?;
    Ok((adapter, token, thread))
}

async fn redeem(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Ok(bytes) = body::to_bytes(request.into_body(), 64 * 1024).await else {
        return bad_request();
    };
    let Ok(mut input) = serde_json::from_slice::<GuestRedeemRequest>(&bytes) else {
        return bad_request();
    };
    input.credential.0 = t3_contracts::wire::trim_js(&input.credential.0).to_owned();
    input.name.0 = t3_contracts::wire::trim_js(&input.name.0).to_owned();
    if input.credential.0.is_empty() || !t3_cloud::guest::valid_guest_name(&input.name.0) {
        return bad_request();
    }
    let Some(adapter) = GuestAdapter::from_domains(&services.domains) else {
        return error_response(denied(GuestFailure::Inactive));
    };
    if services.lifecycle.admit_command().is_err() {
        return error_response(denied(GuestFailure::Rejected));
    }
    let (token, share) = match adapter.sharing.redeem(Sensitive::new(input)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let Ok(mut cookie) = HeaderValue::from_str(&format!(
        "{}={}; Max-Age={}; Path={GUEST_ROUTE_PREFIX}; HttpOnly; Secure; SameSite=Strict",
        cookie_name(&share),
        token.expose(),
        GUEST_SHARE_TTL_MS / 1_000,
    )) else {
        return error_response(denied(GuestFailure::Rejected));
    };
    cookie.set_sensitive(true);
    let mut response = uncached(StatusCode::NO_CONTENT.into_response());
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

async fn session(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    match authorize(&services, credential(&request)).await {
        Ok(_) => uncached(StatusCode::NO_CONTENT.into_response()),
        Err(error) => error_response(error),
    }
}

async fn stream(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let (adapter, token, _) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let events = match adapter.content.stream(&token).await {
        Ok(events) => events,
        Err(error) => return error_response(error),
    };
    sse(events, &services)
}

fn sse(
    events: impl futures::Stream<Item = impl serde::Serialize> + Send + 'static,
    services: &ServiceRegistry,
) -> Response {
    let data = events
        .filter_map(|event| {
            let data = Event::default()
                .json_data(event)
                .ok()
                .map(Ok::<_, Infallible>);
            futures::future::ready(data)
        })
        .take_until(services.shutdown.clone().cancelled_owned());
    let mut response = Sse::new(data)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(20))
                .text("ping"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

async fn item(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(id) = param(&request, "item").filter(|item| !item.is_empty()) else {
        return bad_request();
    };
    let (adapter, _, thread) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    match adapter.item(thread, TurnItemId(id)).await {
        Ok(item) => uncached(Json(item).into_response()),
        Err(error) => error_response(error),
    }
}

async fn history(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(cursor) = param(&request, "cursor").filter(|cursor| !cursor.is_empty()) else {
        return bad_request();
    };
    let (adapter, token, _) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    match adapter.content.history(&token, &cursor).await {
        Ok(page) => uncached(Json(page).into_response()),
        Err(error) => error_response(error),
    }
}

async fn submit(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let credential = credential(&request);
    let Some(share) = credential.as_ref().ok().map(|(share, _)| share.clone()) else {
        return error_response(denied(GuestFailure::Invalid));
    };
    // The session is checked before the body is read, so only a guest can make the server parse
    // and store up to 10 MB.
    let (adapter, token, _) = match authorize(&services, credential).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    if upload::is_multipart(request.headers()) {
        return submit_form(&services, adapter, token, share, request).await;
    }
    let Ok(bytes) = body::to_bytes(request.into_body(), 64 * 1024).await else {
        return bad_request();
    };
    let Ok(mut submission) = serde_json::from_slice::<GuestSubmitRequest>(&bytes) else {
        return bad_request();
    };
    if submission.share_id != share {
        return bad_request();
    }
    submission.text.0 = t3_contracts::wire::trim_js(&submission.text.0).to_owned();
    if submission.text.0.encode_utf16().count()
        > t3_contracts::guest_share::GUEST_MESSAGE_MAX_LENGTH
    {
        return bad_request();
    }
    if services.lifecycle.admit_command().is_err() {
        return error_response(denied(GuestFailure::Rejected));
    }
    match adapter.sharing.submit(&token, submission).await {
        Ok(()) => uncached(StatusCode::NO_CONTENT.into_response()),
        Err(error) => error_response(error),
    }
}

/// A message as multipart form data: text and up to four `file` parts. The work runs to its end
/// in a task of its own, so a guest who hangs up leaves the staged files removed or the message
/// whole, never half stored.
async fn submit_form(
    services: &ServiceRegistry,
    adapter: Arc<GuestAdapter>,
    token: Secret,
    share: GuestShareId,
    request: Request,
) -> Response {
    let headers = request.headers();
    let Some(boundary) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(upload::boundary)
    else {
        return error_response(denied(GuestFailure::Rejected));
    };
    // A declared length over the cap is refused before reading; a chunked body hits the reader's.
    if upload::declared_length(headers).is_some_and(|length| length > upload::MAX_BODY_BYTES) {
        return error_response(denied(GuestFailure::TooLarge));
    }
    if services.lifecycle.admit_command().is_err() {
        return error_response(denied(GuestFailure::Rejected));
    }
    let Some(staging) = adapter.staging_root() else {
        return error_response(denied(GuestFailure::Rejected));
    };
    let body = request.into_body();
    let work = tokio::spawn(async move {
        let message = upload::read(body, boundary, &staging)
            .await
            .map_err(upload::Refused::into_error)?;
        let text = t3_contracts::wire::trim_js(&message.text);
        if message.share != share.0
            || text.encode_utf16().count() > t3_contracts::guest_share::GUEST_MESSAGE_MAX_LENGTH
        {
            return Err(None);
        }
        let request = GuestSubmitRequest {
            share_id: share,
            text: t3_contracts::base_schemas::TrimmedString(text.to_owned()),
        };
        adapter
            .submit(&token, request, &message.uploads)
            .await
            .map_err(Some)
    });
    match work.await {
        Ok(Ok(())) => uncached(StatusCode::NO_CONTENT.into_response()),
        Ok(Err(None)) => bad_request(),
        Ok(Err(Some(error))) => error_response(error),
        Err(_) => error_response(denied(GuestFailure::Rejected)),
    }
}

async fn command_output(
    State(services): State<Arc<ServiceRegistry>>,
    request: Request,
) -> Response {
    let Some(id) = param(&request, "item").filter(|item| !item.is_empty()) else {
        return bad_request();
    };
    let (adapter, token, thread) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let mut output = match adapter.command_output(thread, TurnItemId(id)).await {
        Ok(output) => output,
        Err(error) => return error_response(error),
    };
    if let Err(error) = adapter.sharing.check(&token).await {
        return error_response(error);
    }
    let revoked = async move {
        let spacing = Duration::from_secs(30);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + spacing, spacing);
        loop {
            interval.tick().await;
            if adapter.sharing.check(&token).await.is_err() {
                return;
            }
        }
    };
    let events = async_stream::stream! {
        while let Ok(Some(frame)) = output.pull().await {
            yield frame;
        }
    };
    sse(events.take_until(revoked), &services)
}

/// A file in the shared thread. Images of the four checked types load inline; anything else
/// downloads as bytes, so a shared HTML or SVG file never renders as a page on this origin.
#[cfg(feature = "workspace")]
async fn attachment(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(id) = param(&request, "id").filter(|id| !id.is_empty()) else {
        return bad_request();
    };
    let (adapter, token, _) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let found = match adapter.content.attachment(&token, &id).await {
        Ok(found) => found,
        Err(error) => return error_response(error),
    };
    let Some((file, size)) = adapter.open_attachment(&found.path) else {
        return error_response(denied(GuestFailure::Unavailable));
    };
    let (name, image) = match &found.attachment {
        ChatAttachment::Image(image) => (
            &image.name,
            PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES
                .iter()
                .find(|mime| **mime == image.mime_type),
        ),
        ChatAttachment::File(file) => (&file.name, None),
        ChatAttachment::Unknown(_) => return error_response(denied(GuestFailure::Unavailable)),
    };
    match image {
        Some(mime) => file_response(file, size, mime, None, FILE_POLICY),
        None => file_response(
            file,
            size,
            "application/octet-stream",
            Some(crate::handlers::workspace_terminal::download_disposition(
                Some(name),
            )),
            FILE_POLICY,
        ),
    }
}

/// Only an image an agent reply shows loads; anything else on the host is refused.
#[cfg(feature = "workspace")]
async fn media(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(path) = param(&request, "path").filter(|path| !path.is_empty()) else {
        return bad_request();
    };
    let (adapter, token, _) = match authorize(&services, credential(&request)).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    match adapter
        .content
        .media(&token, std::path::Path::new(&path))
        .await
    {
        Ok(media) => file_response(media.file, media.size, media.mime_type, None, FILE_POLICY),
        Err(error) => error_response(error),
    }
}

/// What a shared file may do on this origin: nothing. It never runs as a page, whatever its bytes
/// (`FILE_HEADERS` in `guest/http.ts`).
#[cfg(feature = "workspace")]
const FILE_POLICY: &str = "default-src 'none'; sandbox";

/// What an agent's HTML page may do: run its scripts in an opaque origin with no cookies, storage
/// or access to these routes. Forms, popups, downloads and nested frames stay off, as on the
/// signed asset route (`sandbox allow-scripts; form-action 'none'; frame-src 'none'`); the
/// TypeScript server also allows forms, popups and downloads. A deliberate, stricter difference.
#[cfg(feature = "workspace")]
const RENDER_POLICY: &str = "sandbox allow-scripts; form-action 'none'; frame-src 'none'";

/// A grant to load one page in a frame that sends no cookie. NSH shows a guest in a
/// `credentialless` frame, which has none of the page's cookies, so the guest page (which has the
/// cookie) asks here, with it, and puts the grant in the frame's address. Only a live session gets
/// one, for a page of the shared thread that exists now; it names one share and one item and ends
/// in minutes or with the share. Nothing about it is logged.
#[cfg(feature = "workspace")]
async fn render_grant(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(item) = param(&request, "item").filter(|item| !item.is_empty()) else {
        return bad_request();
    };
    let credential = credential(&request);
    let share = credential.as_ref().ok().map(|(share, _)| share.clone());
    let (adapter, token, _) = match authorize(&services, credential).await {
        Ok(value) => value,
        Err(error) => return error_response(error),
    };
    let Some(share) = share else {
        return error_response(denied(GuestFailure::Invalid));
    };
    match adapter.content.render_grant(&token, &share, &item).await {
        Ok(grant) => uncached(Json(serde_json::json!({"grant": grant.expose()})).into_response()),
        Err(error) => error_response(error),
    }
}

/// The HTML an agent published into the shared thread, for the guest page's sandboxed frame. The
/// share is checked again on every load, so a closed, replaced or expired link stops it at once.
///
/// The frame is let in by the guest's cookie, or by a grant in the address (`render_grant`).
/// Either way the page goes out as the owner's own `/api/assets` route sends a render: the bootstraps
/// NSH's relay needs spliced in front of the file, which is read only as far as the splice.
#[cfg(feature = "workspace")]
async fn render(State(services): State<Arc<ServiceRegistry>>, request: Request) -> Response {
    let Some(item) = param(&request, "item").filter(|item| !item.is_empty()) else {
        return bad_request();
    };
    let (adapter, page) = if let Some(grant) = param(&request, GUEST_RENDER_GRANT_PARAM) {
        let Some(share) = param(&request, GUEST_SHARE_PARAM).map(GuestShareId) else {
            return error_response(denied(GuestFailure::Invalid));
        };
        let Some(adapter) = GuestAdapter::from_domains(&services.domains) else {
            return error_response(denied(GuestFailure::Inactive));
        };
        match adapter
            .content
            .render_with_grant(&Secret::new(grant), &share, &item)
            .await
        {
            Ok(page) => (adapter, page),
            Err(error) => return error_response(error),
        }
    } else {
        let (adapter, token, _) = match authorize(&services, credential(&request)).await {
            Ok(value) => value,
            Err(error) => return error_response(error),
        };
        match adapter.content.render(&token, &item).await {
            Ok(page) => (adapter, page),
            Err(error) => return error_response(error),
        }
    };
    let Some((file, size)) = adapter.open_attachment(&page.path) else {
        return error_response(denied(GuestFailure::Unavailable));
    };
    page_response(file, size).await
}

/// An agent's page as the owner's asset route sends one: at most the publish ceiling, with the
/// channel and HTML bootstraps spliced into its first bytes and the rest streamed from the open
/// file. Never cached, never sniffed, sandboxed, and the grant in its address goes nowhere.
#[cfg(feature = "workspace")]
async fn page_response(file: std::fs::File, size: u64) -> Response {
    use crate::handlers::workspace_terminal::mcp_app_document::{Prepared, prepare, read_limit};
    // The size comes from the open handle, so a refusal costs no read.
    if size > read_limit(false) {
        return uncached(
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "HTML render is too large to preview.",
            )
                .into_response(),
        );
    }
    let failed = || uncached(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    let Ok(prepared) = prepare(tokio::fs::File::from_std(file), size, false).await else {
        return failed();
    };
    let Prepared::Ready(document) = prepared else {
        return failed();
    };
    let mut response = Response::new(body::Body::empty());
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(document.content_length()),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(RENDER_POLICY),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    *response.body_mut() = document.into_body();
    uncached(response)
}

/// The checked file, streamed from its open handle and no longer than it was when checked, with
/// TypeScript's `FILE_HEADERS`: never cached, never sniffed, and sandboxed by `policy`.
#[cfg(feature = "workspace")]
fn file_response(
    file: std::fs::File,
    size: u64,
    content_type: &'static str,
    disposition: Option<String>,
    policy: &'static str,
) -> Response {
    use tokio::io::AsyncReadExt;
    let failed = || uncached(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    let Ok(modified) = file.metadata().and_then(|metadata| metadata.modified()) else {
        return failed();
    };
    let millis = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let mut response = Response::new(body::Body::from_stream(tokio_util::io::ReaderStream::new(
        tokio::fs::File::from_std(file).take(size),
    )));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    for (name, value) in [
        (header::ETAG, Some(format!("W/\"{size:x}-{millis:x}\""))),
        (
            header::LAST_MODIFIED,
            Some(httpdate::fmt_http_date(modified)),
        ),
        (header::CONTENT_DISPOSITION, disposition),
    ] {
        let Some(value) = value else { continue };
        let Ok(value) = HeaderValue::from_str(&value) else {
            return failed();
        };
        headers.insert(name, value);
    }
    uncached(response)
}
