//! The bytes behind a media action (`MediaActions.tsx` `actionUrl`, `mediaContent.ts`): Save and
//! Copy image read the media itself, bounded, from its host asset (a freshly minted URL), an
//! inline `data:` URL or a web address. Nothing here chooses where bytes go; the save dialog does.

use base64::{Engine, engine::general_purpose::STANDARD};

use super::media_actions::{MediaAsset, MediaSource};
use crate::platform::{Credentials, HttpRequest, Platform, PlatformError};

/// Rust only: the most a saved image or video may hold. TS hands the browser a URL and holds
/// nothing; a native save holds the file in memory before it is written.
pub const MAX_SAVED_MEDIA_BYTES: usize = 100 * 1024 * 1024;
/// Rust only: the most an image put on the clipboard may hold encoded.
pub const MAX_COPIED_IMAGE_BYTES: usize = 25 * 1024 * 1024;

/// TS `actionUrl`'s message for media with no source.
pub const UNAVAILABLE: &str = "This media is unavailable. Try reopening the preview.";
/// TS `readDataUrlBlob`'s message.
pub const UNDECODABLE: &str = "This inline media could not be decoded.";
/// TS `readMediaBlob`'s message for an HTML answer.
pub const WEB_PAGE: &str = "This link returned a web page instead of media. Open the original URL.";
/// TS `fetchMediaBlob`'s desktop message when nothing answered.
pub const UNREACHABLE: &str = "The file could not be fetched. Check the connection and try again.";
/// Rust only: over [`MAX_SAVED_MEDIA_BYTES`] or [`MAX_COPIED_IMAGE_BYTES`].
pub const TOO_LARGE: &str = "This media is too large to save or copy here.";

/// Where an action reads the media from.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaRead {
    /// A host asset: a fresh URL is minted for it, as TS does on every action.
    Asset(MediaAsset),
    /// A `data:` URL, decoded here (TS: desktop `connect-src` omits `data:`).
    Inline(String),
    /// An absolute `http` or `https` address without userinfo.
    Web(String),
}

/// TS `actionUrl`: the host asset when there is one, else the shown source. A source that is
/// neither inline nor a web address (`blob:`, `file:`, `javascript:`) is never read.
pub fn media_read(source: &MediaSource) -> Result<MediaRead, &'static str> {
    if let Some(asset) = &source.asset {
        return Ok(MediaRead::Asset(asset.clone()));
    }
    let src = source.src.as_deref().ok_or(UNAVAILABLE)?;
    if src
        .get(..5)
        .is_some_and(|start| start.eq_ignore_ascii_case("data:"))
    {
        Ok(MediaRead::Inline(src.to_owned()))
    } else {
        parse_web_media_url(src).ok_or(UNAVAILABLE)?;
        Ok(MediaRead::Web(src.to_owned()))
    }
}

fn parse_web_media_url(raw: &str) -> Option<url::Url> {
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    // URL parsing repairs missing authorities and discards empty userinfo.
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains(['@', '\\'])
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    (url.has_host() && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// TS `readDataUrlBlob`, bounded by `limit` decoded bytes: base64 (after its escapes are
/// decoded) or percent-escaped raw bytes, with any fragment dropped.
pub fn data_url_bytes(src: &str, limit: usize) -> Result<Vec<u8>, &'static str> {
    let url = src.split('#').next().unwrap_or(src);
    let rest = url
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
        .map(|_| &url[5..])
        .ok_or(UNDECODABLE)?;
    let (meta, payload) = rest.split_once(',').ok_or(UNDECODABLE)?;
    let base64 = meta
        .split(';')
        .skip(1)
        .any(|parameter| parameter.trim().eq_ignore_ascii_case("base64"));
    // Neither encoding decodes to more bytes than its text: refuse an oversized payload unread.
    let bound = if base64 { limit / 3 * 4 + 4 } else { limit };
    if payload.len() > bound.saturating_mul(3) {
        return Err(TOO_LARGE);
    }
    let unescaped: Vec<u8> = percent_encoding::percent_decode_str(payload).collect();
    let bytes = if base64 {
        // `atob` skips ASCII whitespace.
        let text: Vec<u8> = unescaped
            .into_iter()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        if text.len() > bound {
            return Err(TOO_LARGE);
        }
        STANDARD.decode(&text).map_err(|_| UNDECODABLE)?
    } else {
        unescaped
    };
    if bytes.len() > limit {
        return Err(TOO_LARGE);
    }
    Ok(bytes)
}

/// TS `fetchMediaBlob` and `readMediaBlob` for a web address: one bounded `GET` that sends no
/// cookies, a success status, and never a web page.
pub async fn web_media_bytes(
    platform: &impl Platform,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let parsed = parse_web_media_url(url).ok_or(UNAVAILABLE)?;
    let response = platform
        .http(HttpRequest {
            method: "GET".into(),
            url: parsed.into(),
            headers: Default::default(),
            body: Vec::new(),
            credentials: Credentials::Omit,
            max_response_bytes: limit,
        })
        .await
        .map_err(|error| match error {
            PlatformError::TooLarge => TOO_LARGE.to_owned(),
            _ => UNREACHABLE.to_owned(),
        })?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "The file could not be fetched (HTTP {}).",
            response.status
        ));
    }
    let html = response.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value.split(',').any(|entry| {
                entry
                    .split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
            })
    });
    if html {
        return Err(WEB_PAGE.to_owned());
    }
    if response.body.len() > limit {
        return Err(TOO_LARGE.to_owned());
    }
    Ok(response.body)
}

#[cfg(test)]
#[path = "media_bytes_tests.rs"]
mod tests;
