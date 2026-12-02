use crate::{Error, Result, Secret, SharedClock, crypto, http::Sensitive, iso, store::SecretStore};
use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{pin::Pin, sync::Arc};
use subtle::ConstantTimeEq;
use t3_contracts::{
    base_schemas::{GuestShareId, ThreadId},
    guest_share::*,
    guest_stream::GuestStreamEvent,
};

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
}
fn fail(reason: GuestFailure) -> Error {
    Error::Guest(reason)
}
#[derive(Debug, Clone)]
pub struct GuestThread {
    pub thread_id: ThreadId,
    pub share: Option<ThreadGuestShare>,
    pub archived: bool,
    pub deleted: bool,
}
pub type GuestEvents = Pin<Box<dyn Stream<Item = GuestStreamEvent> + Send>>;
/// Adapter to the event-sourced thread service; mutations must recheck share identity,
/// expiry and one-use redemption atomically when the command commits.
#[async_trait]
pub trait GuestThreads: Send + Sync {
    async fn enabled(&self) -> Result<bool>;
    async fn connect_hostname(&self) -> Result<Option<String>>;
    async fn find_share(&self, id: &GuestShareId) -> Result<Option<ThreadId>>;
    async fn read(&self, id: &ThreadId) -> Result<GuestThread>;
    async fn open(&self, thread: &ThreadId, share: ThreadGuestShare) -> Result<()>;
    async fn redeem(&self, thread: &ThreadId, share: &GuestShareId, name: &str) -> Result<()>;
    async fn submit(&self, thread: &ThreadId, request: GuestSubmitRequest) -> Result<()>;
    /// Must project the guest view and terminate on share replacement/closure.
    async fn stream(&self, thread: &ThreadId, share: &GuestShareId) -> Result<GuestEvents>;
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionClaims {
    kind: String,
    thread_id: ThreadId,
    share_id: GuestShareId,
}
/// What a grant for one agent page carries: one share, its thread, one item, and an end.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenderClaims {
    kind: String,
    thread_id: ThreadId,
    share_id: GuestShareId,
    item_id: String,
    expires_at: i64,
}
/// How long a frame can be loaded or reloaded under one grant.
pub const RENDER_GRANT_TTL_MS: i64 = 5 * 60 * 1000;
const RENDER_GRANT_KIND: &str = "render";
/// A grant is signed over this and its payload, so no session token is a grant or the other way
/// round, whatever its claims say.
const RENDER_GRANT_DOMAIN: &str = "guest-render:";
pub struct GuestSharing {
    threads: Arc<dyn GuestThreads>,
    secrets: SecretStore,
    clock: SharedClock,
}
impl GuestSharing {
    pub fn new(threads: Arc<dyn GuestThreads>, secrets: SecretStore, clock: SharedClock) -> Self {
        Self {
            threads,
            secrets,
            clock,
        }
    }
    async fn key(&self) -> Result<zeroize::Zeroizing<Vec<u8>>> {
        const NAME: &str = "guest-share-signing-key";
        if let Some(key) = self.secrets.get(NAME).await? {
            return Ok(zeroize::Zeroizing::new(key));
        }
        let mut key = zeroize::Zeroizing::new(vec![0; 32]);
        getrandom::fill(&mut key).map_err(|_| Error::Proof)?;
        if self.secrets.create(NAME, &key).await? {
            return Ok(key);
        }
        Ok(zeroize::Zeroizing::new(
            self.secrets.get(NAME).await?.ok_or(Error::Storage)?,
        ))
    }
    async fn signature(&self, payload: &str, truncate: bool) -> Result<String> {
        let key = self.key().await?;
        if key.is_empty() {
            return Err(Error::Storage);
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| Error::Proof)?;
        mac.update(payload.as_bytes());
        let bytes = mac.finalize().into_bytes();
        Ok(crypto::b64(if truncate {
            &bytes[..16]
        } else {
            &bytes[..]
        }))
    }
    pub async fn invite(&self, share: &GuestShareId) -> Result<Secret> {
        Ok(Secret::new(format!(
            "{}.{}",
            share.0,
            self.signature(&format!("guest-invite:{}", share.0), true)
                .await?
        )))
    }
    async fn session(&self, claims: &SessionClaims) -> Result<Secret> {
        let payload = crypto::b64(serde_json::to_vec(claims).map_err(|_| Error::Protocol)?);
        Ok(Secret::new(format!(
            "{payload}.{}",
            self.signature(&payload, false).await?
        )))
    }
    async fn authorize(&self, token: &Secret, invite: bool) -> Result<GuestThread> {
        if token.expose().len() > 16 * 1024 {
            return Err(fail(GuestFailure::Invalid));
        }
        let mut parts = token.expose().split('.');
        let payload = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or(fail(GuestFailure::Invalid))?;
        let signature = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or(fail(GuestFailure::Invalid))?;
        if parts.next().is_some() {
            return Err(fail(GuestFailure::Invalid));
        }
        let expected = self
            .signature(
                &if invite {
                    format!("guest-invite:{payload}")
                } else {
                    payload.to_owned()
                },
                invite,
            )
            .await?;
        let actual = crypto::unb64(signature).map_err(|_| fail(GuestFailure::Invalid))?;
        let expected = crypto::unb64(&expected).map_err(|_| fail(GuestFailure::Invalid))?;
        if !bool::from(actual.ct_eq(&expected)) {
            return Err(fail(GuestFailure::Invalid));
        }
        let claims = if invite {
            let share_id = GuestShareId(payload.to_owned());
            let thread_id = self
                .threads
                .find_share(&share_id)
                .await?
                .ok_or(fail(GuestFailure::Invalid))?;
            SessionClaims {
                kind: "session".into(),
                thread_id,
                share_id,
            }
        } else {
            serde_json::from_slice::<SessionClaims>(
                &crypto::unb64(payload).map_err(|_| fail(GuestFailure::Invalid))?,
            )
            .map_err(|_| fail(GuestFailure::Invalid))?
        };
        if claims.kind != "session" {
            return Err(fail(GuestFailure::Invalid));
        }
        self.live_thread(&claims.thread_id, &claims.share_id, invite)
            .await
    }
    /// The thread, if this share is still the thread's open one: enabled, not archived or deleted,
    /// not expired, on the linked host, and (but for an invite) redeemed by a named guest.
    async fn live_thread(
        &self,
        thread_id: &ThreadId,
        share_id: &GuestShareId,
        invite: bool,
    ) -> Result<GuestThread> {
        let thread = self.threads.read(thread_id).await?;
        let share = thread.share.as_ref().ok_or(fail(GuestFailure::Inactive))?;
        let expires = chrono::DateTime::parse_from_rfc3339(&share.expires_at.0)
            .map_err(|_| fail(GuestFailure::Inactive))?
            .timestamp_millis();
        if !self.threads.enabled().await?
            || thread.archived
            || thread.deleted
            || &share.id != share_id
            || self.clock.now_ms() >= expires
            || (!invite && share.guest_name.is_none())
            || self.threads.connect_hostname().await?.as_deref() != Some(share.host.0.as_str())
        {
            return Err(fail(GuestFailure::Inactive));
        }
        Ok(thread)
    }
    /// A grant to load one page of the shared thread in a frame that sends no cookie. Only a live
    /// session can have one, and the thread and item are the ones the share is for.
    pub async fn render_grant(
        &self,
        session: &Secret,
        share: &GuestShareId,
        item: &str,
    ) -> Result<Secret> {
        let thread = self.authorize(session, false).await?;
        thread
            .share
            .as_ref()
            .filter(|current| &current.id == share)
            .ok_or(fail(GuestFailure::Invalid))?;
        let claims = RenderClaims {
            kind: RENDER_GRANT_KIND.into(),
            thread_id: thread.thread_id.clone(),
            share_id: share.clone(),
            item_id: item.to_owned(),
            expires_at: self.clock.now_ms() + RENDER_GRANT_TTL_MS,
        };
        let payload = crypto::b64(serde_json::to_vec(&claims).map_err(|_| Error::Protocol)?);
        let signature = self
            .signature(&format!("{RENDER_GRANT_DOMAIN}{payload}"), false)
            .await?;
        Ok(Secret::new(format!("{payload}.{signature}")))
    }
    /// The thread a grant opens `item` of, if the grant is genuine, in date and for exactly this
    /// share and item, and the share is still open now.
    pub async fn thread_for_render_grant(
        &self,
        grant: &Secret,
        share: &GuestShareId,
        item: &str,
    ) -> Result<ThreadId> {
        if grant.expose().len() > 16 * 1024 {
            return Err(fail(GuestFailure::Invalid));
        }
        let mut parts = grant.expose().split('.');
        let (Some(payload), Some(signature), None) = (
            parts.next().filter(|part| !part.is_empty()),
            parts.next().filter(|part| !part.is_empty()),
            parts.next(),
        ) else {
            return Err(fail(GuestFailure::Invalid));
        };
        let expected = self
            .signature(&format!("{RENDER_GRANT_DOMAIN}{payload}"), false)
            .await?;
        let actual = crypto::unb64(signature).map_err(|_| fail(GuestFailure::Invalid))?;
        let expected = crypto::unb64(&expected).map_err(|_| fail(GuestFailure::Invalid))?;
        if !bool::from(actual.ct_eq(&expected)) {
            return Err(fail(GuestFailure::Invalid));
        }
        let claims = serde_json::from_slice::<RenderClaims>(
            &crypto::unb64(payload).map_err(|_| fail(GuestFailure::Invalid))?,
        )
        .map_err(|_| fail(GuestFailure::Invalid))?;
        if claims.kind != RENDER_GRANT_KIND
            || &claims.share_id != share
            || claims.item_id != item
            || self.clock.now_ms() >= claims.expires_at
        {
            return Err(fail(GuestFailure::Invalid));
        }
        self.live_thread(&claims.thread_id, &claims.share_id, false)
            .await?;
        Ok(claims.thread_id)
    }
    pub async fn create(
        &self,
        input: GuestShareCreateInput,
    ) -> Result<Sensitive<GuestShareCreateResult>> {
        if !self.threads.enabled().await? {
            return Err(Error::Disabled);
        }
        let host = self
            .threads
            .connect_hostname()
            .await?
            .ok_or(Error::NotLinked)?;
        let parsed =
            url::Url::parse(&format!("https://{host}")).map_err(|_| Error::Configuration)?;
        if parsed.host_str() != Some(&host)
            || parsed.port().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(Error::Configuration);
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| Error::Proof)?;
        let id = GuestShareId(crypto::b64(bytes));
        let now = self.clock.now_ms();
        let share = ThreadGuestShare {
            id: id.clone(),
            host: crate::text(host.clone()),
            created_at: t3_contracts::wire::WireDateTime(iso(now)?),
            expires_at: t3_contracts::wire::WireDateTime(iso(now + GUEST_SHARE_TTL_MS as i64)?),
            guest_name: None,
            messages: Vec::new(),
        };
        self.threads.open(&input.thread_id, share).await?;
        let thread = self.threads.read(&input.thread_id).await?;
        let share = thread
            .share
            .filter(|s| s.id == id)
            .ok_or(Error::Superseded)?;
        let invite = self.invite(&id).await?;
        Ok(Sensitive::new(GuestShareCreateResult {
            url: crate::text(format!("https://{host}/guest#{}", invite.expose())),
            share,
        }))
    }
    pub async fn redeem(
        &self,
        request: Sensitive<GuestRedeemRequest>,
    ) -> Result<(Secret, GuestShareId)> {
        let request = request.expose();
        let name = t3_contracts::wire::trim_js(&request.name.0);
        if !valid_guest_name(name) {
            return Err(fail(GuestFailure::Invalid));
        }
        let thread = self
            .authorize(&Secret::new(request.credential.0.as_str()), true)
            .await?;
        let share = thread.share.as_ref().ok_or(fail(GuestFailure::Inactive))?;
        self.threads
            .redeem(&thread.thread_id, &share.id, name)
            .await?;
        Ok((
            self.session(&SessionClaims {
                kind: "session".into(),
                thread_id: thread.thread_id,
                share_id: share.id.clone(),
            })
            .await?,
            share.id.clone(),
        ))
    }
    pub async fn check(&self, session: &Secret) -> Result<()> {
        self.authorize(session, false).await.map(|_| ())
    }
    /// Resolve a named share from its own verified cookie. The caller never supplies a thread id.
    pub async fn thread_for_session(
        &self,
        session: &Secret,
        share: &GuestShareId,
    ) -> Result<ThreadId> {
        let thread = self.authorize(session, false).await?;
        if thread
            .share
            .as_ref()
            .is_none_or(|current| &current.id != share)
        {
            return Err(fail(GuestFailure::Invalid));
        }
        Ok(thread.thread_id)
    }

    pub async fn submit(&self, session: &Secret, request: GuestSubmitRequest) -> Result<()> {
        let thread = self.authorize(session, false).await?;
        if thread
            .share
            .as_ref()
            .is_none_or(|s| s.id != request.share_id)
        {
            return Err(fail(GuestFailure::StalePage));
        }
        let text = request.text.0.as_str();
        if t3_contracts::wire::trim_js(text).is_empty() {
            return Err(fail(GuestFailure::Empty));
        }
        if text.encode_utf16().count() > GUEST_MESSAGE_MAX_LENGTH {
            return Err(fail(GuestFailure::Rejected));
        }
        self.threads.submit(&thread.thread_id, request).await
    }
    pub async fn stream(&self, session: &Secret) -> Result<GuestEvents> {
        let thread = self.authorize(session, false).await?;
        let share = thread.share.as_ref().ok_or(fail(GuestFailure::Inactive))?;
        let events = self.threads.stream(&thread.thread_id, &share.id).await?;
        let expires = chrono::DateTime::parse_from_rfc3339(&share.expires_at.0)
            .map_err(|_| fail(GuestFailure::Inactive))?
            .timestamp_millis();
        let remaining = expires.saturating_sub(self.clock.now_ms()).max(0) as u64;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(remaining);
        let host = share.host.0.clone();
        let auth = Self::new(
            self.threads.clone(),
            self.secrets.clone(),
            self.clock.clone(),
        );
        let token = session.clone();
        let spacing = std::time::Duration::from_secs(30);
        let interval = tokio::time::interval_at(tokio::time::Instant::now() + spacing, spacing);
        Ok(Box::pin(futures_util::stream::unfold(
            (events, auth, token, interval, host, false),
            move |(mut events, auth, token, mut interval, host, done)| async move {
                if done {
                    return None;
                }
                loop {
                    let mut event = tokio::select! {
                        biased;
                        () = tokio::time::sleep_until(deadline) => {
                            return Some((GuestStreamEvent::Ended, (events, auth, token, interval, host, true)));
                        }
                        _ = interval.tick() => None,
                        event = events.next() => Some(event?),
                    };
                    // Only the 30 s tick re-authorizes, as TypeScript does: share, archive
                    // and delete events end the stream on their own, and a per-event check
                    // multiplies secret, thread and Connect reads by every open stream.
                    if event.is_none() && auth.check(&token).await.is_err() {
                        // The browser reconnects after a temporary settings or tunnel interruption.
                        if !auth.threads.enabled().await.unwrap_or(false)
                            || auth
                                .threads
                                .connect_hostname()
                                .await
                                .ok()
                                .flatten()
                                .as_deref()
                                != Some(&host)
                        {
                            return None;
                        }
                        event = Some(GuestStreamEvent::Ended);
                    }
                    if let Some(event) = event {
                        let ended = matches!(event, GuestStreamEvent::Ended);
                        return Some((event, (events, auth, token, interval, host, ended)));
                    }
                }
            },
        )))
    }
}

/// The guest name is used in the owner's UI and the agent's attribution line.
pub fn valid_guest_name(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= GUEST_NAME_MAX_LENGTH
        && !name.chars().any(|ch| {
            ch.is_control()
                || matches!(ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
}

#[derive(Debug)]
pub struct Upload<'a> {
    pub name: &'a str,
    pub content_type: &'a str,
    pub size: u64,
    pub header: &'a [u8],
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDraft {
    pub image: bool,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
}
pub fn image_signature(mime: &str, header: &[u8]) -> bool {
    match mime {
        "image/png" => header.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => header.starts_with(b"\xff\xd8\xff"),
        "image/gif" => header.starts_with(b"GIF8"),
        "image/webp" => header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}
/// Control characters and separators would break the name in headers and on disk, and direction
/// overrides would let `invoice\u{202e}fdp.exe` show as a PDF (`safeName` in `guestAttachments.ts`).
fn safe_upload_name(name: &str, fallback: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\\' | '/' | '\u{061c}' | '\u{200e}' | '\u{200f}'
                    | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    // `slice(0, 255)` counts UTF-16 units; a pair is kept or dropped whole.
    let mut units = 0;
    let name: String = t3_contracts::wire::trim_js(&replaced)
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 255
        })
        .collect();
    if name.is_empty() {
        fallback.into()
    } else {
        name
    }
}

/// What a multipart part's `Content-Disposition` says, read as the TypeScript server's parser reads
/// it (`parseDisposition` in the `effect` multipart parser): the disposition type, the `name`, and
/// the file name, `filename*` (RFC 8187) taking the place of `filename`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disposition {
    pub kind: String,
    pub name: Option<String>,
    pub filename: Option<String>,
}

/// The characters of a token, with and without the backtick that parameters allow and media types
/// do not.
fn is_parameter_token(c: char) -> bool {
    is_media_token(c) || c == '`'
}
fn is_media_token(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '_' | '!' | '#' | '$' | '%' | '&' | '\'' | '*' | '+' | '.' | '^' | '|' | '~' | '-'
        )
}
/// The end of a quoted string that starts at `at`: text and quoted pairs, which stay as written.
fn quoted_end(chars: &[char], at: usize) -> Option<usize> {
    let mut i = at + 1;
    while let Some(&c) = chars.get(i) {
        match c {
            '"' => return Some(i + 1),
            '\\' => match chars.get(i + 1) {
                Some('\t' | '\u{20}'..='\u{10ffff}') => i += 2,
                _ => return None,
            },
            '\t'
            | '\u{20}'
            | '\u{21}'
            | '\u{23}'..='\u{5b}'
            | '\u{5d}'..='\u{7e}'
            | '\u{80}'..='\u{10ffff}' => i += 1,
            _ => return None,
        }
    }
    None
}
/// The parameters of `header` from its first `;`, each `; key=value` right after the one before
/// and the last at the end, or none when anything else is in the way. `blanks` is what may stand
/// around them, and `spaced` whether it may stand before `=`.
fn parameters(
    chars: &[char],
    start: usize,
    blanks: &[char],
    spaced: bool,
) -> Option<Vec<(String, String)>> {
    let skip = |mut i: usize| {
        while chars.get(i).is_some_and(|c| blanks.contains(c)) {
            i += 1;
        }
        i
    };
    let token = |i: usize| {
        let mut end = i;
        while chars.get(end).is_some_and(|c| is_parameter_token(*c)) {
            end += 1;
        }
        (end > i).then_some(end)
    };
    let mut found = Vec::new();
    let mut i = start;
    while i < chars.len() {
        if chars[i] != ';' {
            return None;
        }
        let key_at = skip(i + 1);
        let key_end = token(key_at)?;
        let equals = if spaced { skip(key_end) } else { key_end };
        if chars.get(equals) != Some(&'=') {
            return None;
        }
        let value_at = if spaced { skip(equals + 1) } else { equals + 1 };
        let (value, value_end) = if chars.get(value_at) == Some(&'"') {
            let end = quoted_end(chars, value_at)?;
            (chars[value_at + 1..end - 1].iter().collect::<String>(), end)
        } else {
            let end = token(value_at)?;
            (chars[value_at..end].iter().collect::<String>(), end)
        };
        found.push((
            chars[key_at..key_end]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase(),
            value,
        ));
        i = skip(value_end);
    }
    Some(found)
}
/// An RFC 8187 value (`filename*`): UTF-8 or ISO-8859-1, percent-encoded.
fn decode_extended(value: &str) -> Option<String> {
    let (charset, rest) = value.split_once('\'')?;
    let (language, encoded) = rest.split_once('\'')?;
    let utf8 = charset.eq_ignore_ascii_case("utf-8");
    if !(utf8 || charset.eq_ignore_ascii_case("iso-8859-1"))
        || !language
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = encoded.get(i + 1..i + 3)?;
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                decoded.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b if b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'&'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                ) =>
            {
                decoded.push(b);
                i += 1;
            }
            _ => return None,
        }
    }
    if utf8 {
        String::from_utf8(decoded).ok()
    } else {
        Some(decoded.into_iter().map(char::from).collect())
    }
}
/// `None` is a header the TypeScript server's parser refuses: a repeated parameter, a quoted
/// string that never closes (a file name that ends in a backslash), a `filename*` that does not
/// decode, or anything that is not a disposition at all.
pub fn parse_disposition(header: &str) -> Option<Disposition> {
    let chars: Vec<char> = header.chars().collect();
    let semicolon = chars.iter().position(|c| *c == ';');
    let kind: String = chars[..semicolon.unwrap_or(chars.len())].iter().collect();
    let kind = t3_contracts::wire::trim_js(&kind);
    if kind.is_empty() || !kind.chars().all(is_media_token) {
        return None;
    }
    let mut found = std::collections::BTreeMap::new();
    if let Some(start) = semicolon {
        for (key, value) in parameters(&chars, start, &[' ', '\t'], true)? {
            if found.insert(key, value).is_some() {
                return None;
            }
        }
    }
    let mut filename = found.get("filename").cloned();
    if let Some(extended) = found.get("filename*") {
        filename = Some(decode_extended(extended)?);
    }
    Some(Disposition {
        kind: kind.to_ascii_lowercase(),
        name: found.get("name").cloned(),
        filename,
    })
}
/// The type a part is taken to have: its `Content-Type`'s media type when the whole header is
/// well formed, else the default of a part with a file name (raw bytes) or without (text).
pub fn part_content_type(header: Option<&str>, has_filename: bool) -> String {
    let parsed = header.and_then(|header| {
        let chars: Vec<char> = header.chars().collect();
        let semicolon = chars.iter().position(|c| *c == ';');
        let kind: String = chars[..semicolon.unwrap_or(chars.len())].iter().collect();
        let kind = t3_contracts::wire::trim_js(&kind);
        let (kind_ok, _) = kind.split_once('/').map_or((false, ()), |(kind, subtype)| {
            (
                !kind.is_empty()
                    && !subtype.is_empty()
                    && kind.chars().all(is_media_token)
                    && subtype.chars().all(is_media_token),
                (),
            )
        });
        if !kind_ok {
            return None;
        }
        if let Some(start) = semicolon {
            parameters(&chars, start, &[' '], false)?;
        }
        Some(kind.to_ascii_lowercase())
    });
    parsed.unwrap_or_else(|| {
        if has_filename {
            "application/octet-stream".to_owned()
        } else {
            "text/plain".to_owned()
        }
    })
}

/// What the files of one message become, as `classifyGuestUploads` decides: supported images as
/// images, anything else that is not an image as a file; other image types, empty files, too many
/// files and too many bytes are refused.
pub fn classify_uploads(uploads: &[Upload<'_>]) -> Result<Vec<AttachmentDraft>> {
    if uploads.len() > GUEST_MESSAGE_MAX_ATTACHMENTS {
        return Err(fail(GuestFailure::TooManyFiles));
    }
    let total = uploads
        .iter()
        .try_fold(0_u64, |sum, u| sum.checked_add(u.size))
        .ok_or(fail(GuestFailure::TooLarge))?;
    if total > GUEST_MESSAGE_MAX_ATTACHMENT_BYTES {
        return Err(fail(GuestFailure::TooLarge));
    }
    uploads
        .iter()
        .map(|upload| {
            let mime =
                t3_contracts::wire::trim_js(upload.content_type.split(';').next().unwrap_or(""))
                    .to_lowercase();
            let mime = if mime.is_empty() {
                "application/octet-stream".to_owned()
            } else {
                mime
            };
            if upload.size == 0 {
                return Err(fail(GuestFailure::UnsupportedFile));
            }
            if mime.starts_with("image/") {
                if !image_signature(&mime, upload.header) {
                    return Err(fail(GuestFailure::UnsupportedFile));
                }
                return Ok(AttachmentDraft {
                    image: true,
                    name: safe_upload_name(upload.name, "image"),
                    mime_type: mime,
                    size: upload.size,
                });
            }
            Ok(AttachmentDraft {
                image: false,
                name: safe_upload_name(upload.name, "file"),
                mime_type: if mime.encode_utf16().count() <= 100 {
                    mime
                } else {
                    "application/octet-stream".to_owned()
                },
                size: upload.size,
            })
        })
        .collect()
}
