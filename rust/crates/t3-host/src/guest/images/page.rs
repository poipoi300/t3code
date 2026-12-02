//! The images the Rust guest page draws for a reply: the page's own markdown reader (`nsh-base`'s
//! `TextView`, composed as `chat_markdown` is there: no math, no plugins), its document walked as
//! the view and `MarkdownLinkPlugin` draw it.

use nsh_base::text_view::{Block, Inline, MarkdownOptions, Parser};

/// Mirror `t3-ui`'s UI table grid caps (`rich.rs`): tables past these bounds degrade to
/// plain text in the guest page, so images inside them are not drawn and must not be authorised.
const MAX_UI_TABLE_COLUMNS: usize = 64;
const MAX_UI_TABLE_CELLS: usize = 2_000;
const MAX_UI_MESSAGE_TABLE_CELLS: usize = 4_000;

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
    let mut table_cells_used = 0usize;
    read_blocks(&document.blocks, &mut sources, &mut table_cells_used);
    for note in &document.footnotes {
        read_blocks(&note.children, &mut sources, &mut table_cells_used);
    }
    sources
}

// Recursion is safe here: the parser bounds how deep its document nests.
fn read_blocks(blocks: &[Block], sources: &mut Vec<String>, table_cells_used: &mut usize) {
    for block in blocks {
        match block {
            Block::Paragraph { content } | Block::Heading { content, .. } => {
                read_inlines(content, sources);
            }
            Block::Blockquote { children, .. } => read_blocks(children, sources, table_cells_used),
            Block::List { items, .. } => {
                for item in items {
                    read_blocks(&item.children, sources, table_cells_used);
                }
            }
            Block::Table(table) => {
                let cols = table.columns();
                let rows = 1 + table.rows.len();
                let cells = cols.saturating_mul(rows);
                if cols > MAX_UI_TABLE_COLUMNS
                    || cells > MAX_UI_TABLE_CELLS
                    || table_cells_used.saturating_add(cells) > MAX_UI_MESSAGE_TABLE_CELLS
                {
                    continue;
                }
                *table_cells_used = table_cells_used.saturating_add(cells);
                for cell in table.head.iter().chain(table.rows.iter().flatten()) {
                    read_inlines(&cell.content, sources);
                }
            }
            Block::Details {
                summary, children, ..
            } => {
                read_inlines(summary, sources);
                read_blocks(children, sources, table_cells_used);
            }
            Block::Custom(node) if node.children.is_empty() => {
                read_inlines(&node.content, sources);
            }
            Block::Custom(node) => read_blocks(&node.children, sources, table_cells_used),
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

#[cfg(test)]
mod tests {
    /// The page's own table caps, read from `t3-ui`'s source: `t3-host` cannot depend on
    /// `t3-ui`, and a cap lowered there without lowering it here would authorise images the
    /// page no longer draws.
    const UI_RICH: &str = include_str!("../../../../t3-ui/src/screens/thread/markdown/rich.rs");

    fn ui_cap(name: &str) -> usize {
        let line = UI_RICH
            .lines()
            .find(|line| line.contains(&format!("const {name}: usize = ")))
            .unwrap_or_else(|| panic!("rich.rs no longer declares {name}"));
        let value = line.rsplit_once('=').expect("a constant").1;
        value
            .trim()
            .trim_end_matches(';')
            .replace('_', "")
            .parse()
            .expect("a number")
    }

    #[test]
    fn table_caps_match_the_page() {
        assert_eq!(super::MAX_UI_TABLE_COLUMNS, ui_cap("MAX_UI_TABLE_COLUMNS"));
        assert_eq!(super::MAX_UI_TABLE_CELLS, ui_cap("MAX_UI_TABLE_CELLS"));
        assert_eq!(
            super::MAX_UI_MESSAGE_TABLE_CELLS,
            ui_cap("MAX_UI_MESSAGE_TABLE_CELLS")
        );
    }
}
