//! Keep the captured CSP ahead of the bootstraps from packages/shared/src/mcpApp.ts.

/// MCP app snapshots: `MCP_APP_MAX_HTML_BYTES` (5 MiB) plus space for the stored CSP metadata.
const MCP_APP_READ_LIMIT: usize = 5 * 1024 * 1024 + 128 * 1024;
/// Published HTML renders: the ceiling `t3-preview` enforces when it publishes a page (25 MiB, images
/// inlined). The TypeScript server streams these without a cap; this route buffers the file to
/// inject the bootstrap, so it keeps the publish ceiling as its bound.
const HTML_RENDER_READ_LIMIT: usize = 25 * 1024 * 1024;

/// The most bytes the route reads before refusing with 413.
pub(super) const fn read_limit(mcp: bool) -> usize {
    if mcp {
        MCP_APP_READ_LIMIT
    } else {
        HTML_RENDER_READ_LIMIT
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

pub(super) fn render(bytes: &[u8], mcp: bool) -> String {
    let html = String::from_utf8_lossy(bytes);
    let html = html.strip_prefix('\u{feff}').unwrap_or(&html);
    let leading = html.trim_start();
    let doctype_end = doctype_tail(leading).map(|tail| html.len() - tail.len());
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

/// The text after a leading doctype, matched like `t3_mcp::apps::inject_csp` does it: any spelling up
/// to the first `>`, so the captured CSP that follows it is always found and kept first.
fn doctype_tail(text: &str) -> Option<&str> {
    let rest = strip_prefix(text, "<!doctype")?;
    Some(&rest[rest.find('>')? + 1..])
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

#[cfg(test)]
mod tests {
    use super::render;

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
