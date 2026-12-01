//! The images a reply's markdown shows (`chatMarkdownImageSources`), as the host paths they name.
//! The guest media route allows exactly these, so everything doubtful names no image: code, comments,
//! plain links, raw-text and inert elements, and sources TypeScript's sanitizer would drop.

use html5ever::{
    tendril::StrTendril,
    tokenizer::{
        BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
        states::RawKind,
    },
};
use t3_shared::markdown_destination::{image_destination_host_path, is_windows_absolute};

pub(super) fn image_paths(text: &str) -> Vec<String> {
    // The same micromark rules as `remark-gfm`; raw HTML stays for the HTML tokenizer below.
    let options = markdown::Options {
        parse: markdown::ParseOptions::gfm(),
        compile: markdown::CompileOptions {
            allow_dangerous_html: true,
            // The sanitizer's own protocol list is applied per source below.
            allow_dangerous_protocol: true,
            ..markdown::CompileOptions::default()
        },
    };
    let Ok(html) = markdown::to_html_with_options(text, &options) else {
        return Vec::new();
    };
    let mut input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    let mut tokenizer = Tokenizer::new(Images::default(), TokenizerOpts::default());
    let _ = tokenizer.feed(&mut input);
    tokenizer.end();
    tokenizer
        .sink
        .sources
        .iter()
        .filter_map(|source| image_destination_host_path(source))
        .collect()
}

#[derive(Default)]
struct Images {
    sources: Vec<String>,
    /// Open elements whose content shows no image: a template is never rendered, and an HTML
    /// parser ignores an image inside a select.
    inert: usize,
    picture: usize,
    /// The color-scheme variants of the open picture, which its image shows instead.
    variants: Vec<String>,
}

fn attribute<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs
        .iter()
        .find(|attribute| &*attribute.name.local == name)
        .map(|attribute| &*attribute.value)
}

/// `hast-util-sanitize`'s protocol check over TypeScript's `src` list; a drive path is kept as
/// `rehypePreserveImageSourceMeta` keeps it.
fn kept(source: &str) -> bool {
    let Some(colon) = source.find(':') else {
        return true;
    };
    let relative = ['/', '?', '#']
        .iter()
        .any(|&end| source.find(end).is_some_and(|at| colon > at));
    let drive = colon == 1
        && is_windows_absolute(&t3_shared::markdown_destination::safe_decode_uri_component(
            source,
        ));
    relative || drive || ["http", "https", "file", "t3-context"].contains(&&source[..colon])
}

fn color_scheme(media: &str) -> bool {
    let Some(query) = media
        .strip_prefix('(')
        .and_then(|query| query.strip_suffix(')'))
    else {
        return false;
    };
    query.split_once(':').is_some_and(|(feature, value)| {
        feature.trim().eq_ignore_ascii_case("prefers-color-scheme")
            && ["dark", "light"]
                .iter()
                .any(|scheme| value.trim().eq_ignore_ascii_case(scheme))
    })
}

impl Images {
    fn start(&mut self, tag: &Tag) -> TokenSinkResult<()> {
        match &*tag.name {
            "template" | "select" => self.inert += 1,
            "picture" => self.picture += 1,
            "source" if self.picture > 0 && attribute(tag, "media").is_some_and(color_scheme) => {
                let candidate = attribute(tag, "srcset")
                    .and_then(|set| set.split_whitespace().next())
                    .map(|url| url.trim_end_matches(','))
                    .filter(|url| !url.is_empty() && kept(url));
                self.variants.extend(candidate.map(str::to_owned));
            }
            "img" if self.inert == 0 => {
                if let Some(source) = attribute(tag, "src").filter(|source| kept(source)) {
                    self.sources.push(source.to_owned());
                }
                self.sources.append(&mut self.variants);
            }
            // The tree builder's part of tokenizing: these elements hold text, not markup.
            "script" => return TokenSinkResult::RawData(RawKind::ScriptData),
            "style" | "iframe" | "xmp" | "noembed" | "noframes" | "noscript" => {
                return TokenSinkResult::RawData(RawKind::Rawtext);
            }
            "textarea" | "title" => return TokenSinkResult::RawData(RawKind::Rcdata),
            "plaintext" => return TokenSinkResult::Plaintext,
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl TokenSink for Images {
    type Handle = ();
    fn process_token(&mut self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        match tag.kind {
            TagKind::StartTag => return self.start(&tag),
            TagKind::EndTag => match &*tag.name {
                "template" | "select" => self.inert = self.inert.saturating_sub(1),
                "picture" => {
                    self.picture = self.picture.saturating_sub(1);
                    self.variants.clear();
                }
                _ => {}
            },
        }
        TokenSinkResult::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_images_a_reply_shows_name_a_path() {
        for (markdown, paths) in [
            ("![shot](/work/shot.png)", vec!["/work/shot.png"]),
            ("![shot](</work/my shot.png>)", vec!["/work/my shot.png"]),
            (
                "![shot](/work/my%20shot.png?x=1)",
                vec!["/work/my shot.png"],
            ),
            ("![shot](file:///work/shot.png)", vec!["/work/shot.png"]),
            (
                "![shot][ref]\n\n[ref]: /work/ref.png",
                vec!["/work/ref.png"],
            ),
            (
                "| a |\n|---|\n| ![s](/work/cell.png) |",
                vec!["/work/cell.png"],
            ),
            ("<img src=\"/work/raw.png\">", vec!["/work/raw.png"]),
            (
                "text <IMG SRC='/work/upper.png'/> text",
                vec!["/work/upper.png"],
            ),
            ("![w](C:\\work\\a.png)", vec!["C:/work/a.png"]),
            (
                "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png 2x\"><img src=\"/work/light.png\"></picture>",
                vec!["/work/light.png", "/work/dark.png"],
            ),
            // Nothing below shows an image.
            ("[a link](/work/linked.png)", vec![]),
            ("`![code](/work/code.png)`", vec![]),
            (
                "```\n![fence](/work/fence.png)\n<img src=/work/fence2.png>\n```",
                vec![],
            ),
            ("    ![indented](/work/indented.png)", vec![]),
            ("\\![escaped](/work/escaped.png)", vec![]),
            ("<!-- <img src=\"/work/comment.png\"> -->", vec![]),
            ("<!--\n![comment](/work/comment.png)\n-->", vec![]),
            ("<script>\"<img src=/work/script.png>\"</script>", vec![]),
            ("<style><img src=\"/work/style.png\"></style>", vec![]),
            (
                "<textarea><img src=\"/work/textarea.png\"></textarea>",
                vec![],
            ),
            (
                "<template><img src=\"/work/template.png\"></template>",
                vec![],
            ),
            ("<select><img src=\"/work/select.png\"></select>", vec![]),
            (
                "<div title=\"<img src=/work/attribute.png>\">x</div>",
                vec![],
            ),
            ("<a href=\"/work/anchor.png\">x</a>", vec![]),
            ("<img data-local-src=\"/work/authored.png\">", vec![]),
            ("<img src=\"javascript:/work/protocol.png\">", vec![]),
            ("![d](data:image/png;base64,AAAA)", vec![]),
            ("plain /work/prose.png", vec![]),
        ] {
            assert_eq!(image_paths(markdown), paths, "{markdown}");
        }
    }
}
