//! Keep the captured CSP ahead of the bootstraps from packages/shared/src/mcpApp.ts.
//!
//! Only the start of a document is read and rewritten: HTML renders may be 25 MiB, so the route holds a
//! bounded window of raw bytes and streams the remainder from the file.
use axum::body::{Body, Bytes};
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt, Take};
use tokio_util::io::ReaderStream;

/// MCP app snapshots: `MCP_APP_MAX_HTML_BYTES` (5 MiB) plus space for the stored CSP metadata.
const MCP_APP_READ_LIMIT: usize = 5 * 1024 * 1024 + 128 * 1024;
/// Published HTML renders: the ceiling `t3-preview` enforces when it publishes a page (25 MiB, images
/// inlined). The TypeScript server streams these without a cap; this route keeps the publish ceiling
/// as its bound.
const HTML_RENDER_READ_LIMIT: usize = 25 * 1024 * 1024;

/// The largest file the route serves; a larger one is refused with 413 before any byte is read.
pub(super) const fn read_limit(mcp: bool) -> u64 {
    (if mcp {
        MCP_APP_READ_LIMIT
    } else {
        HTML_RENDER_READ_LIMIT
    }) as u64
}

/// Room for a byte order mark, whitespace and a doctype ahead of the splice point.
const HTML_PREFIX_BYTES: usize = 16 * 1024;
/// The stored CSP metadata of an MCP app (see `MCP_APP_READ_LIMIT`) follows the doctype.
const MCP_CSP_BYTES: usize = 128 * 1024;

/// How much of the start of a document is ever held in memory. The bootstrap is spliced into this
/// window and the rest of the file streams from disk untouched.
pub(super) const fn prefix_window(mcp: bool) -> usize {
    if mcp {
        HTML_PREFIX_BYTES + MCP_CSP_BYTES
    } else {
        HTML_PREFIX_BYTES
    }
}

const CHANNEL_BOOTSTRAP: &str = include_str!("guest_channel.js");
const HTML_BOOTSTRAP: &str = include_str!("guest_html.js");
const COOKIE_BOOTSTRAP: &str = r#"<script>(function(){try{void document.cookie;}catch(error){if(error&&error.name==="SecurityError"){Object.defineProperty(document,"cookie",{configurable:true,get:function(){return "";},set:function(){}});}}})();</script>"#;
const THEME_BOOTSTRAP: &str = r#"<script>
(() => {
  try {
    const initial = new URLSearchParams(location.search).get("t3-color-scheme");
    if (initial === "light" || initial === "dark") {
      const meta = document.createElement("meta");
      meta.name = "color-scheme";
      meta.content = initial;
      document.head.append(meta);
    }
  } catch {}
  window.addEventListener("message", (event) => {
    if (event.source !== window.parent) return;
    const message = event.data;
    if (!message || message.jsonrpc !== "2.0") return;
    const theme = message.method === "ui/notifications/host-context-changed"
      ? message.params?.theme
      : message.id !== undefined && message.method === undefined
        ? message.result?.hostContext?.theme
        : undefined;
    if (theme === "light" || theme === "dark") {
      document.documentElement.style.colorScheme = theme;
    }
  });
})();
</script>"#;

/// A document ready to send: the rewritten start, then the unread rest of the file.
pub(super) struct Document<R> {
    first: Vec<u8>,
    rest: Take<R>,
}

pub(super) enum Prepared<R> {
    Ready(Document<R>),
    /// The captured CSP does not fit the window, so it cannot be kept first.
    CspTooLarge,
}

impl<R: AsyncRead + Unpin + Send + 'static> Document<R> {
    /// The exact size of the body, known without reading the rest of the file.
    pub(super) fn content_length(&self) -> u64 {
        self.first.len() as u64 + self.rest.limit()
    }

    pub(super) fn into_body(self) -> Body {
        let first = futures::stream::once(std::future::ready(Ok::<_, std::io::Error>(
            Bytes::from(self.first),
        )));
        Body::from_stream(first.chain(ReaderStream::new(self.rest)))
    }
}

/// Read at most `prefix_window` bytes of `reader`, which holds `size` bytes, and splice the bootstraps in.
/// Fails if the file ends inside the window, short of `size`: the declared length would be wrong.
pub(super) async fn prepare<R: AsyncRead + Unpin>(
    mut reader: R,
    size: u64,
    mcp: bool,
) -> std::io::Result<Prepared<R>> {
    let window_len = size.min(prefix_window(mcp) as u64);
    let mut window = Vec::with_capacity(window_len as usize);
    (&mut reader)
        .take(window_len)
        .read_to_end(&mut window)
        .await?;
    if (window.len() as u64) < window_len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let Some(first) = splice(&window, mcp, size > window_len) else {
        return Ok(Prepared::CspTooLarge);
    };
    Ok(Prepared::Ready(Document {
        first,
        rest: reader.take(size - window_len),
    }))
}

/// The window with the bootstraps spliced in. `truncated` says the file continues past the window.
/// None when the window ends where the captured CSP is, or may be, still unfinished.
fn splice(window: &[u8], mcp: bool, truncated: bool) -> Option<Vec<u8>> {
    let bom = if window.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let html = &window[bom..];
    let leading = skip_whitespace(html);
    let doctype_end = doctype_len(&html[leading..]).map(|len| leading + len);
    let after_doctype = doctype_end.unwrap_or(0);
    let meta_at = after_doctype + skip_whitespace(&html[after_doctype..]);
    let split = if mcp {
        match csp_meta_len(&html[meta_at..]) {
            CspMeta::Complete(len) => meta_at + len,
            CspMeta::Open if truncated => return None,
            CspMeta::Open | CspMeta::Absent => after_doctype,
        }
    } else {
        after_doctype
    };
    let (prefix, body) = html.split_at(split);

    let mut output = Vec::with_capacity(
        html.len() + CHANNEL_BOOTSTRAP.len() + COOKIE_BOOTSTRAP.len() + THEME_BOOTSTRAP.len() + 64,
    );
    if doctype_end.is_none() {
        output.extend_from_slice(b"<!doctype html>");
    }
    output.extend_from_slice(prefix);
    output.extend_from_slice(b"<script>");
    output.extend_from_slice(CHANNEL_BOOTSTRAP.as_bytes());
    if !mcp {
        output.extend_from_slice(HTML_BOOTSTRAP.as_bytes());
    }
    output.extend_from_slice(b"</script>");
    if mcp {
        output.extend_from_slice(COOKIE_BOOTSTRAP.as_bytes());
        output.extend_from_slice(THEME_BOOTSTRAP.as_bytes());
    }
    output.extend_from_slice(body);
    Some(output)
}

fn skip_whitespace(text: &[u8]) -> usize {
    text.iter()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count()
}

fn starts_with_ignore_case(text: &[u8], prefix: &[u8]) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// The length of a leading doctype, matched like `t3_mcp::apps::inject_csp` does it: any spelling up
/// to the first `>`, so the captured CSP that follows it is always found and kept first.
fn doctype_len(text: &[u8]) -> Option<usize> {
    const OPEN: &[u8] = b"<!doctype";
    if !starts_with_ignore_case(text, OPEN) {
        return None;
    }
    let close = text[OPEN.len()..].iter().position(|&byte| byte == b'>')?;
    Some(OPEN.len() + close + 1)
}

enum CspMeta {
    Absent,
    /// The text ends before the captured CSP does, or before it can be told apart from it.
    Open,
    Complete(usize),
}

fn csp_meta_len(text: &[u8]) -> CspMeta {
    const OPEN: &[u8] = b"<meta";
    const ATTRIBUTES: &[u8] = b"http-equiv=\"Content-Security-Policy\" content=\"";
    if let Err(found) = expect_ignore_case(text, OPEN) {
        return found;
    }
    let gap = skip_whitespace(&text[OPEN.len()..]);
    let attributes_at = OPEN.len() + gap;
    if gap == 0 && attributes_at < text.len() {
        return CspMeta::Absent;
    }
    if let Err(found) = expect_ignore_case(&text[attributes_at..], ATTRIBUTES) {
        return found;
    }
    let value_at = attributes_at + ATTRIBUTES.len();
    let value = &text[value_at..];
    let Some(quote) = value.iter().position(|&byte| byte == b'"') else {
        return CspMeta::Open;
    };
    match value.get(quote + 1) {
        Some(&b'>') => CspMeta::Complete(value_at + quote + 2),
        Some(_) => CspMeta::Absent,
        None => CspMeta::Open,
    }
}

/// `Open` when the text ends while still matching `expected`, `Absent` when it differs.
fn expect_ignore_case(text: &[u8], expected: &[u8]) -> Result<(), CspMeta> {
    let seen = text.len().min(expected.len());
    if !text[..seen].eq_ignore_ascii_case(&expected[..seen]) {
        Err(CspMeta::Absent)
    } else if seen < expected.len() {
        Err(CspMeta::Open)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Prepared, prefix_window, prepare, read_limit, splice};
    use std::pin::Pin;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    fn render(input: &[u8], mcp: bool) -> String {
        String::from_utf8(splice(input, mcp, false).expect("a complete document")).unwrap()
    }

    /// Counts the bytes the route takes from the file.
    struct Counting<R> {
        inner: R,
        reads: Arc<AtomicU64>,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for Counting<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
            self.reads
                .fetch_add((buf.filled().len() - before) as u64, Ordering::SeqCst);
            poll
        }
    }

    fn endless(size: u64) -> (Counting<tokio::io::Take<tokio::io::Repeat>>, Arc<AtomicU64>) {
        let reads = Arc::new(AtomicU64::new(0));
        let reader = Counting {
            inner: tokio::io::AsyncReadExt::take(tokio::io::repeat(b'x'), size),
            reads: reads.clone(),
        };
        (reader, reads)
    }

    #[tokio::test]
    async fn preparing_a_document_never_reads_more_than_the_prefix_window() {
        for mcp in [false, true] {
            let size = read_limit(mcp);
            let (reader, reads) = endless(size);
            let Prepared::Ready(document) = prepare(reader, size, mcp).await.unwrap() else {
                panic!("a document without a CSP is ready");
            };
            let window = prefix_window(mcp) as u64;
            assert_eq!(reads.load(Ordering::SeqCst), window, "mcp={mcp}");
            let added = document.first.len() as u64 - window;
            assert!(added < 32 * 1024, "the bootstraps stay small: {added}");
            assert_eq!(document.content_length(), size + added, "mcp={mcp}");
        }
    }

    #[tokio::test]
    async fn the_body_streams_the_rest_of_the_file_in_small_chunks() {
        let size = 3 * 1024 * 1024;
        let (reader, reads) = endless(size);
        let Prepared::Ready(document) = prepare(reader, size, false).await.unwrap() else {
            panic!("ready");
        };
        let length = document.content_length();
        let mut stream = document.into_body().into_data_stream();
        let (mut total, mut largest) = (0, 0);
        while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
            let chunk = chunk.unwrap();
            total += chunk.len() as u64;
            largest = largest.max(chunk.len());
            assert!(
                reads.load(Ordering::SeqCst) <= total.max(prefix_window(false) as u64) + 64 * 1024,
                "the file is read ahead of the client"
            );
        }
        assert_eq!(total, length);
        assert_eq!(reads.load(Ordering::SeqCst), size);
        assert!(largest <= prefix_window(false) + 32 * 1024, "{largest}");
    }

    #[tokio::test]
    async fn a_captured_csp_that_does_not_fit_the_window_is_refused() {
        let mut bytes =
            b"<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"".to_vec();
        bytes.resize(prefix_window(true) + 1024, b'a');
        let size = bytes.len() as u64;
        assert!(matches!(
            prepare(bytes.as_slice(), size, true).await.unwrap(),
            Prepared::CspTooLarge
        ));
        // A document that merely ends inside the tag is as malformed as before.
        let short = &bytes[..200];
        assert!(matches!(
            prepare(short, short.len() as u64, true).await.unwrap(),
            Prepared::Ready(_)
        ));
    }

    // LOW-8: wherever the window cuts the captured CSP tag, the document is refused.
    #[tokio::test]
    async fn a_captured_csp_cut_anywhere_by_the_window_is_refused() {
        const DOCTYPE: &str = "<!doctype html>";
        let window = prefix_window(true);
        for inside in 0..=META.len() + 1 {
            let pad = " ".repeat(window - DOCTYPE.len() - inside);
            let bytes = format!("{DOCTYPE}{pad}{META}<script>vendor()</script>").into_bytes();
            let size = bytes.len() as u64;
            match prepare(bytes.as_slice(), size, true).await.unwrap() {
                Prepared::CspTooLarge => assert!(inside < META.len(), "inside={inside}"),
                Prepared::Ready(document) => {
                    assert!(
                        inside >= META.len(),
                        "served with {inside} bytes of the tag"
                    );
                    let first = String::from_utf8(document.first).unwrap();
                    assert!(first.find(META).unwrap() < first.find("<script>").unwrap());
                }
            }
        }
        // A cut tag that is not the captured CSP's is no reason to refuse.
        for other in ["<p>", "<metadata>", "<meta charset=\"utf-8\">"] {
            let pad = " ".repeat(window - DOCTYPE.len() - other.len());
            let bytes = format!("{DOCTYPE}{pad}{other}<p>rest</p>").into_bytes();
            let size = bytes.len() as u64;
            assert!(
                matches!(
                    prepare(bytes.as_slice(), size, true).await.unwrap(),
                    Prepared::Ready(_)
                ),
                "{other}"
            );
        }
    }

    // LOW-8: the length is declared from the size seen at open; a shorter file must not be served.
    #[tokio::test]
    async fn a_file_that_shrank_before_the_window_was_read_fails() {
        let bytes = b"<!doctype html><p>short</p>";
        let window = prefix_window(false) as u64;
        for size in [bytes.len() as u64 + 1, window, window * 2] {
            let error = prepare(bytes.as_slice(), size, false).await.err();
            assert_eq!(
                error.map(|error| error.kind()),
                Some(std::io::ErrorKind::UnexpectedEof),
                "size={size}"
            );
        }
    }

    #[tokio::test]
    async fn a_doctype_that_does_not_end_in_the_window_gets_its_own() {
        let mut bytes = b"<!doctype html".to_vec();
        bytes.resize(prefix_window(false) * 2, b' ');
        let size = bytes.len() as u64;
        let Prepared::Ready(document) = prepare(bytes.as_slice(), size, false).await.unwrap()
        else {
            panic!("ready");
        };
        assert!(document.first.starts_with(b"<!doctype html><script>"));
        assert!(document.first.ends_with(&bytes[..prefix_window(false)]));
        assert_eq!(document.rest.limit(), size - prefix_window(false) as u64);
    }

    #[test]
    fn bytes_that_are_not_utf8_are_kept() {
        let mut input = b"<!doctype html><p>".to_vec();
        input.extend_from_slice(&[0xff, 0xfe]);
        let output = splice(&input, false, false).unwrap();
        assert!(output.ends_with(b"<p>\xff\xfe"));
    }

    const META: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; connect-src 'none'\">";

    fn assert_csp_first(input: &str) {
        let output = render(input.as_bytes(), true);
        let csp = output
            .find("Content-Security-Policy")
            .expect("the captured CSP is kept");
        let script = output.find("<script>").expect("the bootstrap is injected");
        assert!(
            csp < script,
            "the bootstrap runs before the captured CSP applies:\n{output}"
        );
        let doctypes = output.to_ascii_lowercase().matches("<!doctype").count();
        assert_eq!(doctypes, 1, "a second doctype was added:\n{output}");
        assert!(output.contains("<script>vendor()</script>"));
    }

    #[test]
    fn the_captured_csp_stays_first_after_any_doctype_spelling() {
        for doctype in [
            "<!doctype html>",
            "<!DOCTYPE html>",
            "<!DOCTYPE html >",
            "<!DocType   html\n>",
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"http://www.w3.org/TR/html4/strict.dtd\">",
        ] {
            for prefix in ["", "\u{feff}", " \n\t", "\u{feff}\r\n"] {
                assert_csp_first(&format!("{prefix}{doctype}{META}<script>vendor()</script>"));
            }
        }
    }

    #[test]
    fn a_document_without_a_doctype_gets_one_and_keeps_the_csp_first() {
        let output = render(format!("{META}<script>vendor()</script>").as_bytes(), true);
        assert!(output.starts_with("<!doctype html>"));
        assert!(output.find("Content-Security-Policy").unwrap() < output.find("<script>").unwrap());
    }
}
