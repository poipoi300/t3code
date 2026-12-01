//! The images the Rust guest page draws for a reply: the page's own markdown reader (`nsh-base`'s
//! `TextView`, composed as `chat_markdown` is there: no math, no plugins), its document walked as
//! the view and `MarkdownLinkPlugin` draw it.

use nsh_base::text_view::{Block, Inline, MarkdownOptions, Parser};

/// The source of every image the page draws, the ones behind a closed disclosure included.
pub(super) fn image_sources(text: &str, streaming: bool) -> Vec<String> {
    let document = Parser::new()
        .options(MarkdownOptions {
            math: false,
            streaming,
            ..MarkdownOptions::default()
        })
        .markdown(text);
    let mut sources = Vec::new();
    read_blocks(&document.blocks, &mut sources);
    for note in &document.footnotes {
        read_blocks(&note.children, &mut sources);
    }
    sources
}

// Recursion is safe here: the parser bounds how deep its document nests.
fn read_blocks(blocks: &[Block], sources: &mut Vec<String>) {
    for block in blocks {
        match block {
            Block::Paragraph { content } | Block::Heading { content, .. } => {
                read_inlines(content, sources);
            }
            Block::Blockquote { children, .. } => read_blocks(children, sources),
            Block::List { items, .. } => {
                for item in items {
                    read_blocks(&item.children, sources);
                }
            }
            Block::Table(table) => {
                for cell in table.head.iter().chain(table.rows.iter().flatten()) {
                    read_inlines(&cell.content, sources);
                }
            }
            Block::Details {
                summary, children, ..
            } => {
                read_inlines(summary, sources);
                read_blocks(children, sources);
            }
            Block::Custom(node) if node.children.is_empty() => {
                read_inlines(&node.content, sources);
            }
            Block::Custom(node) => read_blocks(&node.children, sources),
            // Code, formulas and rules draw no image; neither does a kind added later until it
            // is read here.
            _ => {}
        }
    }
}

fn read_inlines(content: &[Inline], sources: &mut Vec<String>) {
    for inline in content {
        match inline {
            Inline::Image(image) => sources.push(image.src.clone()),
            Inline::Link { url, content, .. } if keeps_content(url) => {
                read_inlines(content, sources);
            }
            Inline::Strong { content }
            | Inline::Emphasis { content }
            | Inline::Strikethrough { content }
            | Inline::Underline { content }
            | Inline::Highlight { content, .. }
            | Inline::Superscript { content }
            | Inline::Subscript { content }
            | Inline::Small { content } => read_inlines(content, sources),
            Inline::Custom(node) => read_inlines(&node.content, sources),
            _ => {}
        }
    }
}

/// Whether a link surely shows what it wraps. The page draws a thread link, and a file link whose
/// label only repeats its path, as a chip without their content, so only a link to a web page
/// counts: an image inside any other link is not served.
fn keeps_content(url: &str) -> bool {
    let web = ["http://", "https://", "//"].iter().any(|prefix| {
        url.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    });
    web && !url.starts_with("https://app.t3.codes/threads/")
}
