//! Keep the captured CSP ahead of the bootstraps from packages/shared/src/mcpApp.ts.

/// The snapshot limit plus space for stored CSP metadata.
pub(super) const READ_LIMIT: usize = 5 * 1024 * 1024 + 128 * 1024;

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

pub(super) fn render(bytes: &[u8], mcp: bool) -> String {
    let html = String::from_utf8_lossy(bytes);
    let html = html.strip_prefix('\u{feff}').unwrap_or(&html);
    let leading = html.trim_start();
    let doctype_end = strip_prefix(leading, "<!doctype html>").map(|tail| html.len() - tail.len());
    let after_doctype = &html[doctype_end.unwrap_or(0)..];
    let meta = after_doctype.trim_start();
    let tail = if mcp {
        csp_meta_tail(meta).unwrap_or(after_doctype)
    } else {
        after_doctype
    };
    let (prefix, body) = html.split_at(html.len() - tail.len());

    let mut output = String::with_capacity(
        html.len() + CHANNEL_BOOTSTRAP.len() + COOKIE_BOOTSTRAP.len() + THEME_BOOTSTRAP.len(),
    );
    if doctype_end.is_none() {
        output.push_str("<!doctype html>");
    }
    output.push_str(prefix);
    output.push_str("<script>");
    output.push_str(CHANNEL_BOOTSTRAP);
    if !mcp {
        output.push_str(HTML_BOOTSTRAP);
    }
    output.push_str("</script>");
    if mcp {
        output.push_str(COOKIE_BOOTSTRAP);
        output.push_str(THEME_BOOTSTRAP);
    }
    output.push_str(body);
    output
}

fn strip_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn csp_meta_tail(text: &str) -> Option<&str> {
    let attributes = strip_prefix(text, "<meta")?;
    let trimmed = attributes.trim_start();
    if trimmed.len() == attributes.len() {
        return None;
    }
    let value = strip_prefix(trimmed, "http-equiv=\"Content-Security-Policy\" content=\"")?;
    let (_, after_value) = value.split_once('"')?;
    after_value.strip_prefix('>')
}
