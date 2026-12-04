//! The images a reply's markdown shows, as the host paths they name. The guest media route allows
//! exactly these: what TypeScript's `chatMarkdownImageSources` names and the Rust guest page also
//! draws ([`page`]), so everything doubtful names no image: code, comments, plain links, hidden,
//! raw-text and inert elements, and sources TypeScript's sanitizer would drop.

mod page;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use html5ever::{
    Attribute, ExpandedName, LocalName, ParseOpts, QualName, local_name, namespace_url, ns,
    parse_fragment,
    tendril::{StrTendril, TendrilSink},
    tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeBuilderOpts, TreeSink},
};
use t3_shared::markdown_destination::{image_destination_host_path, safe_decode_uri_component};

/// A longer reply names no image: the readers slow down with the square of some shapes.
const MAX_REPLY_BYTES: usize = 128 * 1024;
/// The readers recurse once for each level of nesting, and a reply can nest a level a byte. The
/// size is reserved; only what a reply uses is committed.
const PARSE_STACK_BYTES: usize = 256 * 1024 * 1024;

/// The host paths of the images the reply `text` shows; `streaming` while it is still arriving, as
/// the page reads it then.
pub(super) fn image_paths(text: &str, streaming: bool) -> Vec<String> {
    if text.len() > MAX_REPLY_BYTES {
        return Vec::new();
    }
    // A thread of its own: for the stack, and because `markdown-rs` panics on a few shapes. Such a
    // reply names no image, and the share's other replies still do.
    in_reader_thread(|| shown_paths(text, streaming)).unwrap_or_default()
}

/// Runs `work` on a reader thread with [`PARSE_STACK_BYTES`] of stack; `None` if the thread cannot
/// start or `work` panicked.
fn in_reader_thread<R: Send>(work: impl FnOnce() -> R + Send) -> Option<R> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(PARSE_STACK_BYTES)
            .spawn_scoped(scope, work)
            .ok()
            .and_then(|reader| reader.join().ok())
    })
}

/// Limits mirroring `nsh-base`'s table bounds so `markdown::to_html_with_options`'s phantom
/// `<td></td>` padding and `html5ever` cannot exhaust server memory on wide/tall GFM tables.
///
/// A reply with a table past a cap, or whose tables together pass the document cap, names **no
/// image at all**, not even one outside the tables: the host cannot copy what TypeScript would
/// show of it without building the table, so it fails closed ([`typescript_paths`] is `None`).
/// That is the safe direction (the media route authorises less, never more), and it is wider than
/// the page, which only degrades the table: these caps are far above what the page draws (64
/// columns, 2,000 cells for a table, 4,000 for the reply), so a reply the page shows in full can
/// still get no media. An image and 20 tables of 20 columns by 100 rows (40,000 cells in all) or
/// one table of 100 by 170 (17,000 cells) are drawn by the page and authorise nothing, while 16
/// of the 20-by-100 tables (32,000 cells) authorise the image. An image *inside* a table past the
/// page's own cap is not authorised in either case (`oversized_tables_do_not_exhaust_memory_and_
/// keep_outside_images` covers the page's side of it).
const MAX_GFM_TABLE_COLUMNS: usize = 256;
const MAX_GFM_TABLE_CELLS: usize = 16_384;
const MAX_DOCUMENT_GFM_TABLE_CELLS: usize = 32_768;

fn shown_paths(text: &str, streaming: bool) -> Vec<String> {
    let drawn: HashSet<String> = page::image_sources(text, streaming)
        .iter()
        .filter_map(|source| image_destination_host_path(source))
        .collect();
    if drawn.is_empty() {
        return Vec::new();
    }
    let mut paths = typescript_paths(text).unwrap_or_default();
    paths.retain(|path| drawn.contains(path));
    paths
}

/// `chatMarkdownImageSources`, as host paths; `None` where it cannot be copied.
fn typescript_paths(text: &str) -> Option<Vec<String>> {
    // The HTML parser reads every line ending as a line feed.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let tree = markdown::to_mdast(&text, &markdown::ParseOptions::gfm()).ok()?;
    if gfm_tables_exceed_budget(&tree) {
        return None;
    }
    let html = to_html(&text, true)?;
    if differs_from_typescript(&text, &html, &tree) {
        return None;
    }
    let sources = parse(html).image_sources();
    Some(
        sources
            .iter()
            .filter_map(|source| image_destination_host_path(source))
            .collect(),
    )
}

/// Exact GFM table cell count from `to_mdast` (`align.len() × rows`, matching `to_html`'s
/// phantom-cell padding rule), checked before `to_html` ever runs so multi-table replies
/// cannot evade the server memory budget.
fn gfm_tables_exceed_budget(tree: &markdown::mdast::Node) -> bool {
    use markdown::mdast::Node;
    let mut total_cells = 0usize;
    let mut pending = vec![tree];
    while let Some(node) = pending.pop() {
        if let Node::Table(table) = node {
            let cols = table.align.len();
            let rows = table.children.len();
            let cells = cols.saturating_mul(rows);
            if cols > MAX_GFM_TABLE_COLUMNS || cells > MAX_GFM_TABLE_CELLS {
                return true;
            }
            total_cells = total_cells.saturating_add(cells);
            if total_cells > MAX_DOCUMENT_GFM_TABLE_CELLS {
                return true;
            }
        }
        if let Some(children) = node.children() {
            pending.extend(children.iter());
        }
    }
    false
}

/// The same micromark rules as `remark-gfm`; raw HTML stays as written for the HTML parser when
/// `raw`, and is escaped into text otherwise.
fn to_html(text: &str, raw: bool) -> Option<String> {
    let options = markdown::Options {
        parse: markdown::ParseOptions::gfm(),
        compile: markdown::CompileOptions {
            allow_dangerous_html: raw,
            // The sanitizer's own protocol list is applied per source below.
            allow_dangerous_protocol: true,
            ..markdown::CompileOptions::default()
        },
    };
    markdown::to_html_with_options(text, &options).ok()
}

/// An HTML parser's own tree, set up as `rehype-raw` sets up parse5: a fragment in a `<template>`
/// context with scripting off.
fn parse(html: String) -> Tree {
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let context = QualName::new(None, ns!(html), local_name!("template"));
    parse_fragment(Tree::new(), options, context, Vec::new()).one(html)
}

/// Whether one string of HTML cannot be trusted to show what TypeScript's tree shows, so the
/// reply names no image:
///
/// - `rehype-raw` hands parse5 the reply node by node, resetting and stalling its tokenizer
///   between them. Raw HTML that leaves the HTML parser inside a comment, a tag, a raw-text
///   element or foreign content, or that writes a `<!` declaration, with more of the reply after
///   it, cannot be copied.
/// - A footnote only footnotes refer to is not rendered, but this markdown parser renders it.
fn differs_from_typescript(text: &str, html: &str, tree: &markdown::mdast::Node) -> bool {
    use markdown::mdast::Node;
    if !text.contains('<') && !text.contains("[^") {
        return false;
    }
    // The leaves in order, and the footnotes each footnote (`None`: the reply itself) refers to.
    let mut leaves = Vec::new();
    let mut footnotes = HashSet::new();
    let mut references: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    let mut pending = vec![(tree, None)];
    while let Some((node, mut within)) = pending.pop() {
        match node {
            Node::FootnoteDefinition(definition) => {
                within = Some(definition.identifier.as_str());
                footnotes.insert(definition.identifier.as_str());
            }
            Node::FootnoteReference(reference) => {
                references
                    .entry(within)
                    .or_default()
                    .push(&reference.identifier);
            }
            _ => {}
        }
        match node.children() {
            Some(children) => pending.extend(children.iter().rev().map(|child| (child, within))),
            None => leaves.push(node),
        }
    }
    let mut shown = HashSet::new();
    let mut reached = vec![None];
    while let Some(from) = reached.pop() {
        for &to in references.get(&from).into_iter().flatten() {
            if shown.insert(to) {
                reached.push(Some(to));
            }
        }
    }
    if references
        .values()
        .flatten()
        .any(|to| footnotes.contains(to) && !shown.contains(to))
    {
        return true;
    }
    let chunks: Vec<&str> = leaves
        .iter()
        .filter_map(|leaf| match leaf {
            Node::Html(html) => Some(html.value.trim_start()),
            _ => None,
        })
        .collect();
    // Left open at the very end of the reply, HTML hides nothing. A footnote's content moves to
    // the end, so with one any of the reply may follow.
    let ends_open = footnotes.is_empty() && matches!(leaves.last(), Some(Node::Html(_)));
    let followed = &chunks[..chunks.len() - usize::from(ends_open)];
    if followed.is_empty() {
        return false;
    }
    if followed
        .iter()
        .any(|chunk| chunk.matches("<!").count() != chunk.matches("<!--").count())
    {
        return true;
    }
    let Some(mut ends) =
        to_html(text, false).and_then(|escaped| chunk_ends(html, &escaped, &chunks))
    else {
        return true;
    };
    if ends_open {
        ends.pop();
    }
    !all_closed(text, html, &ends)
}

/// Where each raw HTML chunk of `html` ends, found against the same reply with its raw HTML
/// escaped: the two differ only there. `None` if a difference is none of `chunks`, which are in
/// the order the reply writes them.
fn chunk_ends(html: &str, escaped: &str, chunks: &[&str]) -> Option<Vec<usize>> {
    fn escape(chunk: &str) -> String {
        chunk
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }
    let known: HashSet<&str> = chunks.iter().copied().filter(|c| !c.is_empty()).collect();
    let mut lengths: Vec<usize> = known.iter().map(|chunk| chunk.len()).collect();
    lengths.sort_unstable_by(|a, b| b.cmp(a));
    lengths.dedup();
    let (mut at, mut escaped_at, mut next) = (0, 0, 0);
    let mut ends = Vec::new();
    loop {
        let same = html.as_bytes()[at..]
            .iter()
            .zip(&escaped.as_bytes()[escaped_at..])
            .take_while(|(a, b)| a == b)
            .count();
        at += same;
        escaped_at += same;
        if at == html.len() && escaped_at == escaped.len() {
            return Some(ends);
        }
        let rest = html.as_bytes().get(at..)?;
        let escaped_rest = escaped.as_bytes().get(escaped_at..)?;
        let here = |chunk: &str| {
            let written = escape(chunk);
            (!chunk.is_empty()
                && rest.starts_with(chunk.as_bytes())
                && escaped_rest.starts_with(written.as_bytes()))
            .then_some((chunk.len(), written.len()))
        };
        // The reply's next chunk, else any: footnotes are moved to the end.
        let (length, written) = chunks.get(next).and_then(|chunk| here(chunk)).or_else(|| {
            lengths.iter().find_map(|&length| {
                let chunk = std::str::from_utf8(rest.get(..length)?).ok()?;
                known.contains(chunk).then(|| here(chunk))?
            })
        })?;
        at += length;
        escaped_at += written;
        next += 1;
        ends.push(at);
    }
}

/// Whether an element written at each of `ends` is read as an HTML element outside foreign
/// content: the tree builder was then not left inside a comment, a tag, a raw-text element, a
/// `<select>` or `<svg>`/`<math>` there.
fn all_closed(text: &str, html: &str, ends: &[usize]) -> bool {
    let name = mark_name(&text.to_ascii_lowercase());
    let mut marked = String::new();
    let mut from = 0;
    for (index, &end) in ends.iter().enumerate() {
        marked.push_str(&html[from..end]);
        marked.push_str(&format!("<{name}-{index}></{name}-{index}>"));
        from = end;
    }
    marked.push_str(&html[from..]);
    parse(marked).html_elements_named(&format!("{name}-")) == ends.len()
}

/// A mark name `t3-end{n}` such that the reply never writes `t3-end{n}-`, so only the marks
/// themselves are counted. `n` is the smallest number the reply leaves free, found in one pass:
/// growing the name until it is unused instead lets a reply make every mark as long as itself.
fn mark_name(lower: &str) -> String {
    let taken: HashSet<usize> = lower
        .match_indices("t3-end")
        .filter_map(|(at, found)| {
            let rest = &lower[at + found.len()..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            // `t3-end-` and a number too long to parse can never be a free name.
            let marked = digits > 0 && rest.as_bytes().get(digits) == Some(&b'-');
            marked.then(|| rest[..digits].parse().ok()).flatten()
        })
        .collect();
    let free = (0..)
        .find(|n| !taken.contains(n))
        .expect("a reply names finitely many marks");
    format!("t3-end{free}")
}

const DOCUMENT: usize = 0;

/// A parsed node. Text is dropped: only elements decide which images show.
#[derive(Default)]
struct Node {
    /// `None` for the document, a comment and a template's contents.
    name: Option<QualName>,
    attributes: Vec<Attribute>,
    parent: Option<usize>,
    children: Vec<usize>,
    /// A template's contents hang here, not under it, so a walk of the tree never shows them.
    template_contents: Option<usize>,
    integration_point: bool,
}

struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    fn new() -> Self {
        Self {
            nodes: vec![Node::default()],
        }
    }

    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn is(&self, node: usize, name: &LocalName) -> bool {
        self.nodes[node]
            .name
            .as_ref()
            .is_some_and(|own| own.local == *name)
    }

    fn attribute(&self, node: usize, name: &str) -> Option<&str> {
        self.nodes[node]
            .attributes
            .iter()
            .find(|attribute| &*attribute.name.local == name)
            .map(|attribute| &*attribute.value)
    }

    /// Where `node` sits among its parent's children.
    fn position(&self, node: usize) -> Option<(usize, usize)> {
        let parent = self.nodes[node].parent?;
        let at = self.nodes[parent]
            .children
            .iter()
            .rposition(|&child| child == node)?;
        Some((parent, at))
    }

    fn detach(&mut self, node: usize) {
        if let Some((parent, at)) = self.position(node) {
            self.nodes[parent].children.remove(at);
            self.nodes[node].parent = None;
        }
    }

    /// `moveColorSchemeSourcesToImage`: the first source of the picture for each color scheme,
    /// dark then light, wherever it stands beside the image.
    fn color_schemes(&self, picture: usize, image: usize) -> [Option<String>; 2] {
        // A variant the reply writes on the image itself holds its place and is not read.
        let mut taken =
            ["data-dark-src", "data-light-src"].map(|name| self.attribute(image, name).is_some());
        let mut variants = [None, None];
        for &source in &self.nodes[picture].children {
            if !self.is(source, &local_name!("source")) {
                continue;
            }
            let Some(scheme) = self.attribute(source, "media").and_then(color_scheme) else {
                continue;
            };
            // A candidate's URL runs to the first space (a descriptor such as `2x` may follow).
            let url = self
                .attribute(source, "srcset")
                .and_then(|set| set.split_whitespace().next())
                .map(|url| url.trim_end_matches(','))
                .filter(|url| !url.is_empty());
            let Some(url) = url else {
                continue;
            };
            if !taken[scheme] {
                taken[scheme] = true;
                variants[scheme] = Some(if is_drive_href(url) {
                    format!("file:///{}", url.replace('\\', "/"))
                } else {
                    url.to_owned()
                });
            }
        }
        variants
    }

    /// How many names starting with `prefix` stand as HTML elements outside foreign content.
    fn html_elements_named(&self, prefix: &str) -> usize {
        let mut found = HashSet::new();
        // Not recursive, as below.
        let mut pending = vec![DOCUMENT];
        while let Some(node) = pending.pop() {
            let node = &self.nodes[node];
            if let Some(name) = &node.name {
                if name.ns != ns!(html) {
                    continue;
                }
                if name.local.starts_with(prefix) {
                    found.insert(&name.local);
                }
            }
            pending.extend(node.template_contents);
            pending.extend(&node.children);
        }
        found.len()
    }

    /// The sources of every rendered image, in document order.
    fn image_sources(&self) -> Vec<String> {
        let mut sources = Vec::new();
        let mut variants = HashMap::new();
        // Not recursive: a reply can nest elements deeper than the stack allows.
        let mut pending = vec![DOCUMENT];
        while let Some(node) = pending.pop() {
            let picture = self.is(node, &local_name!("picture"));
            if picture {
                let image = self.nodes[node]
                    .children
                    .iter()
                    .copied()
                    .find(|&child| self.is(child, &local_name!("img")));
                if let Some(image) = image {
                    variants.insert(image, self.color_schemes(node, image));
                }
            }
            if self.is(node, &local_name!("img")) {
                let shown = self.attribute(node, "src").map(str::to_owned);
                sources.extend(
                    std::iter::once(shown)
                        .chain(variants.remove(&node).into_iter().flatten())
                        .flatten()
                        .filter(|source| kept(source)),
                );
            }
            pending.extend(
                self.nodes[node]
                    .children
                    .iter()
                    .rev()
                    .copied()
                    // A picture's sources are dropped, with anything inside them.
                    .filter(|&child| !(picture && self.is(child, &local_name!("source")))),
            );
        }
        sources
    }
}

impl TreeSink for Tree {
    type Handle = usize;
    type Output = Self;

    fn finish(self) -> Self {
        self
    }

    fn parse_error(&mut self, _message: Cow<'static, str>) {}

    fn get_document(&mut self) -> usize {
        DOCUMENT
    }

    fn elem_name<'a>(&'a self, target: &'a usize) -> ExpandedName<'a> {
        const UNNAMED: &QualName = &QualName {
            prefix: None,
            ns: ns!(),
            local: local_name!(""),
        };
        self.nodes[*target]
            .name
            .as_ref()
            .unwrap_or(UNNAMED)
            .expanded()
    }

    fn create_element(
        &mut self,
        name: QualName,
        attributes: Vec<Attribute>,
        flags: ElementFlags,
    ) -> usize {
        let template_contents = flags.template.then(|| self.add(Node::default()));
        self.add(Node {
            name: Some(name),
            attributes,
            template_contents,
            integration_point: flags.mathml_annotation_xml_integration_point,
            ..Node::default()
        })
    }

    fn create_comment(&mut self, _text: StrTendril) -> usize {
        self.add(Node::default())
    }

    fn create_pi(&mut self, _target: StrTendril, _data: StrTendril) -> usize {
        self.add(Node::default())
    }

    fn append(&mut self, parent: &usize, child: NodeOrText<usize>) {
        if let NodeOrText::AppendNode(child) = child {
            self.nodes[child].parent = Some(*parent);
            self.nodes[*parent].children.push(child);
        }
    }

    fn append_based_on_parent_node(
        &mut self,
        element: &usize,
        previous: &usize,
        child: NodeOrText<usize>,
    ) {
        if self.nodes[*element].parent.is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(previous, child);
        }
    }

    fn append_doctype_to_document(
        &mut self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&mut self, target: &usize) -> usize {
        self.nodes[*target].template_contents.unwrap_or(*target)
    }

    fn same_node(&self, x: &usize, y: &usize) -> bool {
        x == y
    }

    fn set_quirks_mode(&mut self, _mode: QuirksMode) {}

    fn append_before_sibling(&mut self, sibling: &usize, child: NodeOrText<usize>) {
        if let NodeOrText::AppendNode(child) = child {
            self.detach(child);
            if let Some((parent, at)) = self.position(*sibling) {
                self.nodes[parent].children.insert(at, child);
                self.nodes[child].parent = Some(parent);
            }
        }
    }

    fn add_attrs_if_missing(&mut self, target: &usize, attributes: Vec<Attribute>) {
        let own = &mut self.nodes[*target].attributes;
        for attribute in attributes {
            if own.iter().all(|other| other.name != attribute.name) {
                own.push(attribute);
            }
        }
    }

    fn remove_from_parent(&mut self, target: &usize) {
        self.detach(*target);
    }

    fn reparent_children(&mut self, node: &usize, new_parent: &usize) {
        let children = std::mem::take(&mut self.nodes[*node].children);
        for &child in &children {
            self.nodes[child].parent = Some(*new_parent);
        }
        self.nodes[*new_parent].children.extend(children);
    }

    fn is_mathml_annotation_xml_integration_point(&self, node: &usize) -> bool {
        self.nodes[*node].integration_point
    }
}

/// `isWindowsDrivePathHref`.
fn is_drive_href(source: &str) -> bool {
    matches!(
        safe_decode_uri_component(source).as_bytes(),
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic()
    )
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
    relative
        || is_drive_href(source)
        || ["http", "https", "file", "t3-context"].contains(&&source[..colon])
}

/// The slot of a `(prefers-color-scheme: ...)` query: dark, then light.
fn color_scheme(media: &str) -> Option<usize> {
    let (feature, value) = media
        .strip_prefix('(')?
        .strip_suffix(')')?
        .split_once(':')?;
    if !feature.trim().eq_ignore_ascii_case("prefers-color-scheme") {
        return None;
    }
    ["dark", "light"]
        .iter()
        .position(|scheme| value.trim().eq_ignore_ascii_case(scheme))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replies whose raw HTML ends differently for each part's tags than for the whole: the
    /// image stands in a comment or a `<select>`, and no page shows it.
    const RAW_STATE_CASES: &[&str] = &[
        "<div><svg><style><b><textarea></style>\n\n<!-- </textarea><img src=\"/work/a.png\"> -->",
        "<div><math><style><b><textarea></style>\n\n<!-- </textarea><img src=\"/work/a.png\"> -->",
        "<div><svg>\n\n<style><b><textarea></style>\n\n<!-- </textarea><img src=\"/work/a.png\"> -->",
        "<div><math>\n\n<style><b><textarea></style>\n\n<!-- </textarea><img src=\"/work/a.png\"> -->",
        "<div><svg><style><b><textarea></style>\n\n<select></textarea><img src=\"/work/a.png\"></select>",
        "<div><math><style><b><textarea></style>\n\n<select></textarea><img src=\"/work/a.png\"></select>",
        "<div><select><style></select><textarea></style>\n\n<!-- </textarea><img src=\"/work/a.png\"> -->",
    ];

    #[test]
    fn a_mark_name_stays_short_whatever_the_reply_writes() {
        assert_eq!(mark_name("plain"), "t3-end0");
        assert_eq!(
            mark_name("<t3-end-1> <t3-end0-2> t3-end1-x t3-end2x-"),
            "t3-end2"
        );
        // A reply cannot make the name, and so every mark, as long as itself.
        let padded = format!("t3-end{}-", "x".repeat(65_000));
        assert_eq!(mark_name(&padded), "t3-end0");
        let counted: String = (0..5_000).map(|n| format!("t3-end{n}-")).collect();
        assert_eq!(mark_name(&counted), "t3-end5000");
        // A number too long to parse names nothing.
        assert_eq!(mark_name(&format!("t3-end{}-", "9".repeat(40))), "t3-end0");
    }

    #[test]
    fn raw_html_that_swallows_the_next_block_names_no_image() {
        for case in RAW_STATE_CASES {
            assert_eq!(typescript_paths(case), None, "{case}");
            for streaming in [false, true] {
                assert!(image_paths(case, streaming).is_empty(), "{case}");
            }
        }
        // A reply may write a mark's name itself: it does not stand in for the one swallowed.
        let faked = "<div><t3-end-1></t3-end-1></div>\n\n<div><textarea>\n\n</textarea><img src=\"/work/a.png\">";
        assert_eq!(typescript_paths(faked), None);
        // HTML again inside foreign content is still inside it.
        let foreign = "<div><svg><foreignObject>\n\n![a](/work/a.png)";
        assert_eq!(typescript_paths(foreign), None);
        // Raw HTML closed again hides nothing.
        for closed in [
            "<div><svg><style></style></svg></div>\n\n![a](/work/a.png)",
            "<div><select><option>x</option></select></div>\n\n![a](/work/a.png)",
            "<textarea></textarea>\n\n<title></title>\n\n<script></script>\n\n![a](/work/a.png)",
            "<details>\r\n<summary>s</summary>\r\n\r\n![a](/work/a.png)\r\n\r\n</details>",
        ] {
            assert_eq!(image_paths(closed, false), ["/work/a.png"], "{closed}");
        }
    }

    /// TypeScript shows these; the Rust guest page does not, so no guest may read them.
    #[test]
    fn an_image_the_guest_page_does_not_draw_names_no_path() {
        for case in [
            "<img src=\"/work/a.png\" hidden>",
            "<img src=\"/work/a.png\" aria-hidden=\"true\">",
            "<img src=\"/work/a.png\" style=\"display: none\">",
            "<div hidden><img src=\"/work/a.png\"></div>",
            "<audio><img src=\"/work/a.png\"></audio>",
            "<video><img src=\"/work/a.png\"></video>",
            "<code><img src=\"/work/a.png\"></code>",
            "<kbd><img src=\"/work/a.png\"></kbd>",
            "x <code>![a](/work/a.png)</code>",
            "<pre><img src=\"/work/a.png\"></pre>",
            "<noscript><img src=\"/work/a.png\"></noscript>",
            "[![notes.md](/work/a.png)](/work/notes.md)",
            "[![a](/work/a.png)](t3-thread://v1/thread)",
            "[![a](/work/a.png)](https://app.t3.codes/threads/env/thread)",
        ] {
            assert!(image_paths(case, false).is_empty(), "{case}");
        }
        // A dark or light source is never loaded by the page, only the image itself.
        let picture = "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"><img src=\"/work/light.png\"></picture>";
        assert_eq!(
            typescript_paths(picture).unwrap(),
            ["/work/light.png", "/work/dark.png"]
        );
        assert_eq!(image_paths(picture, false), ["/work/light.png"]);
        // An image in a link to a web page is drawn.
        assert_eq!(
            image_paths("[![a](/work/a.png)](https://example.com/x)", false),
            ["/work/a.png"]
        );
    }

    #[test]
    fn a_streaming_reply_is_read_as_the_page_reads_it_while_it_arrives() {
        // The page closes the code span the reply leaves open, so the image is code until the
        // reply ends.
        let open = "`code ![a](/work/a.png)";
        assert_eq!(image_paths(open, false), ["/work/a.png"]);
        assert!(image_paths(open, true).is_empty());
    }

    #[test]
    fn the_reader_is_the_guest_page_s_own_revision() {
        let pin = |manifest: &str, dep: &str| {
            let prefix = format!("{dep} =");
            let line = manifest
                .lines()
                .find(|line| line.starts_with(&prefix))
                .expect(dep);
            let rev = line.split("rev = \"").nth(1).expect("rev");
            rev.split('"').next().expect("rev").to_owned()
        };
        let host = include_str!("../../Cargo.toml");
        let ui_rev = pin(include_str!("../../../t3-ui/Cargo.toml"), "nsh-base");
        assert_eq!(pin(host, "nsh-base"), ui_rev, "move both pins together");
        assert_eq!(pin(host, "markdown"), ui_rev, "keep nsh-markdown in sync");
    }

    #[test]
    fn a_reply_the_parser_cannot_survive_names_no_image() {
        let image = "![a](/work/a.png)\n\n";
        // Upstream `markdown-rs` 1.0.0 panicked on these; vendored `nsh-markdown` survives
        // and matches TypeScript's `chatMarkdownImageSources`.
        for shape in ["a\n-|\n- <", "i\n-\n--\ne\n-"] {
            let text = format!("{image}{shape}");
            assert_eq!(image_paths(&text, false), ["/work/a.png"], "{shape:?}");
        }
        // Deeper than a worker's stack holds: still read.
        let deep = format!("{image}{}<b>x</b>", ">".repeat(20_000));
        assert_eq!(image_paths(&deep, false), ["/work/a.png"]);
        // Too long to read.
        let long = format!("{image}{}", "word ".repeat(30_000));
        assert!(image_paths(&long, false).is_empty());
    }

    /// A wide GFM table header over `rows` one-cell rows: `to_html` pads each row to the header's
    /// width, `rows²` cells in all.
    fn padded_gfm_table(rows: usize) -> String {
        format!(
            "![ok](/work/ok.png)\n\n{}\n{}\n{}",
            "|a".repeat(rows),
            "|-".repeat(rows),
            "b\n".repeat(rows),
        )
    }

    #[test]
    fn a_padded_table_is_refused_before_it_is_built() {
        // 96 KB, within `MAX_REPLY_BYTES`, that pads to 256 million cells: the table budget must
        // refuse it from the markdown tree, before the HTML or its parse is built. Built first,
        // it took over 20 minutes; the bounded reader fails this in seconds instead.
        let reply = padded_gfm_table(16_000);
        assert!((90 * 1024..=MAX_REPLY_BYTES).contains(&reply.len()));
        let (paths, _) = read_within(&reply, TABLE_READ_LIMIT);
        assert!(paths.is_empty());
    }

    #[test]
    fn oversized_tables_do_not_exhaust_memory_and_keep_outside_images() {
        // 48 KB HTML table with colspan=64 and empty rows (previously OOM-killed at 6 GB).
        let html = format!(
            "![ok](/work/ok.png)\n\n<table>\n<tr>{}</tr>\n{}</table>",
            "<td colspan=64>x</td>".repeat(1_300),
            "<tr></tr>\n".repeat(3_900),
        );
        assert_eq!(read_within(&html, TABLE_READ_LIMIT).0, ["/work/ok.png"]);

        // 24 KB and 96 KB GFM tables with wide headers and short body rows: the guest page reader
        // degrades the table without OOM and keeps the outside image, while `image_paths` refuses
        // the reply fail-closed before `to_html` can pad phantom `<td>` cells into O(cols × rows).
        for n in [4_000usize, 16_000usize] {
            let gfm = padded_gfm_table(n);
            assert_eq!(page::image_sources(&gfm, false), ["/work/ok.png"]);
            assert!(read_within(&gfm, TABLE_READ_LIMIT).0.is_empty());
        }

        // Round 3 Finding 1 (`B3_trick_500`): a 1-column table followed by a heading and a
        // 256×500 table inside the same non-blank run, repeated to ~130 KB (8.2M padded cells).
        // Exact `to_mdast` table cell counting must catch it fail-closed before `to_html` runs.
        let block = format!(
            "|a|\n|-|\nx\n# h\n{}\n{}\n{}\n",
            "|a".repeat(256),
            "|-".repeat(256),
            "b\n".repeat(500),
        );
        let mut trick = String::from("![ok](/work/ok.png)\n\n");
        while trick.len() + block.len() <= MAX_REPLY_BYTES {
            trick.push_str(&block);
        }
        assert!(read_within(&trick, TABLE_READ_LIMIT).0.is_empty());

        // UI table-cap parity: an image inside a table past the UI's 2,000-cell cap is degraded
        // to text by the guest page and must not be authorised, while an outside image still is.
        let medium_table = format!(
            "![outside](/work/outside.png)\n\n{}\n{}\n| ![inside](/work/inside.png) {}\n{}",
            "|a".repeat(50),
            "|-".repeat(50),
            "|x".repeat(49),
            "b\n".repeat(49),
        );
        assert_eq!(
            read_within(&medium_table, TABLE_READ_LIMIT).0,
            ["/work/outside.png"]
        );
    }

    #[test]
    fn tables_past_the_reply_cap_authorise_no_image_outside_them() {
        // The documented examples (see `MAX_GFM_TABLE_COLUMNS`): the guest page draws all of these
        // replies, and the host authorises the image only while the tables' cells stay within
        // `MAX_DOCUMENT_GFM_TABLE_CELLS`, and each table within `MAX_GFM_TABLE_CELLS`.
        let table = |columns: usize, rows: usize| {
            format!(
                "{}|\n{}|\n{}",
                "|a".repeat(columns),
                "|-".repeat(columns),
                format!("{}|\n", "|b".repeat(columns)).repeat(rows - 1),
            )
        };
        let reply = |tables: usize, columns: usize, rows: usize| {
            let table = table(columns, rows);
            format!(
                "![ok](/work/ok.png)\n\n{}",
                format!("{table}\n").repeat(tables)
            )
        };
        // 16 tables of 20 columns by 100 rows (32,000 cells in all): authorised.
        assert_eq!(image_paths(&reply(16, 20, 100), false), ["/work/ok.png"]);
        // 20 of them (40,000 cells), or one table of 100 by 170 (17,000 cells): not.
        assert!(image_paths(&reply(20, 20, 100), false).is_empty());
        assert!(image_paths(&reply(1, 100, 170), false).is_empty());
    }

    #[test]
    fn a_table_wider_than_the_column_cap_authorises_no_image_outside_it() {
        // A table of two rows is far inside the cell caps whatever its width (514 cells at 257
        // columns), so only `MAX_GFM_TABLE_COLUMNS` refuses it: 256 columns still authorise the
        // image outside the table, 257 authorise nothing.
        let reply = |columns: usize| {
            format!(
                "![ok](/work/ok.png)\n\n{}|\n{}|\n{}|\n",
                "|a".repeat(columns),
                "|-".repeat(columns),
                "|b".repeat(columns),
            )
        };
        assert_eq!(
            image_paths(&reply(MAX_GFM_TABLE_COLUMNS), false),
            ["/work/ok.png"]
        );
        assert!(image_paths(&reply(MAX_GFM_TABLE_COLUMNS + 1), false).is_empty());
    }

    /// The time the test thread has spent on a CPU. Wall-clock bounds failed under the gate's
    /// load (2026-12-02); the thread's CPU time only grows while it runs.
    fn thread_cpu_time() -> std::time::Duration {
        #[cfg(target_os = "linux")]
        {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
            std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
        }
        #[cfg(not(target_os = "linux"))]
        {
            static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            START.get_or_init(std::time::Instant::now).elapsed()
        }
    }

    /// The CPU time a table reply may take on the reader thread.
    const TABLE_READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
    /// The CPU time any other reply here may take: the slowest shapes cost a few seconds in a
    /// debug build.
    const READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

    /// The CPU time the thread at `/proc/<task>` has spent, from its scheduler statistics (in
    /// nanoseconds); `None` where the kernel does not keep them.
    fn task_cpu_time(task: &std::path::Path) -> Option<std::time::Duration> {
        let stats =
            std::fs::read_to_string(std::path::Path::new("/proc").join(task).join("schedstat"))
                .ok()?;
        let nanos = stats.split_whitespace().next()?.parse().ok()?;
        Some(std::time::Duration::from_nanos(nanos))
    }

    /// What `image_paths` reads from `reply`, and the CPU time it took on the reader thread that
    /// does it: `image_paths` only waits on that thread, so its own caller's CPU time would be
    /// about nothing. CPU time, not wall-clock time: other tests and builds cannot inflate it.
    ///
    /// The test thread watches the reader and fails as soon as it has spent `limit`, so a reply
    /// that would take minutes fails in seconds. Where the kernel shows no thread's CPU time it
    /// watches the wall clock instead, at four times `limit`. A reader that ran past the limit is
    /// left running until the test process ends.
    fn read_within(reply: &str, limit: std::time::Duration) -> (Vec<String>, std::time::Duration) {
        assert!(
            reply.len() <= MAX_REPLY_BYTES,
            "image_paths would not read it"
        );
        let reply = reply.to_owned();
        let (task_sender, task) = std::sync::mpsc::channel();
        let reader = std::thread::Builder::new()
            .stack_size(PARSE_STACK_BYTES)
            .spawn(move || {
                let _ = task_sender.send(std::fs::read_link("/proc/thread-self").ok());
                let t0 = thread_cpu_time();
                let paths = shown_paths(&reply, false);
                (paths, thread_cpu_time() - t0)
            })
            .expect("the reader starts");
        let task = task.recv().expect("the reader names its thread");
        let started = std::time::Instant::now();
        while !reader.is_finished() {
            let spent = task.as_deref().and_then(task_cpu_time);
            match spent {
                Some(spent) => assert!(
                    spent < limit,
                    "the reader spent {spent:?} of CPU, past its {limit:?}, and is still reading"
                ),
                None => assert!(
                    started.elapsed() < limit * 4,
                    "the reader is still reading after {:?}",
                    started.elapsed()
                ),
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (paths, cost) = reader.join().expect("the reader finished");
        assert!(
            cost < limit,
            "the reader spent {cost:?}, past its {limit:?}"
        );
        (paths, cost)
    }

    fn parse_cost(reply: &str) -> std::time::Duration {
        read_within(reply, READ_LIMIT).1
    }

    #[test]
    fn quadratic_markdown_shapes_finish_fast_in_host() {
        let prefix = "![ok](/work/ok.png)\n\n";
        let fill = |pat: &str, max_bytes: usize| {
            let budget = max_bytes - prefix.len();
            format!("{prefix}{}", pat.repeat(budget / pat.len()))
        };
        let cases = [
            ("a <? 128KB", fill("a <?", MAX_REPLY_BYTES)),
            ("a <!-- 128KB", fill("a <!-- ", MAX_REPLY_BYTES)),
            (
                "deep > 120k",
                format!("{prefix}{}<b>x</b>", ">".repeat(120_000)),
            ),
        ];
        for (name, reply) in cases {
            let cost = parse_cost(&reply);
            assert!(
                cost < std::time::Duration::from_secs(5),
                "host image_paths was too slow on {name}: {cost:?}"
            );
        }
    }

    #[test]
    fn parse_cost_counts_the_reader_thread() {
        // `image_paths` reads on a thread of its own: the calling thread only waits, so its CPU time
        // (70 µs for this reply) says nothing about the reading (about two seconds in a debug build
        // before the reader was fixed, a few hundred milliseconds now).
        let reply = format!("![ok](/work/ok.png)\n\n{}x <b>y</b>", "- ".repeat(10_000));
        let cost = parse_cost(&reply);
        assert!(
            cost > std::time::Duration::from_millis(10),
            "the cost of reading a 10,000-level list was only {cost:?}: the wrong thread was timed"
        );
        #[cfg(target_os = "linux")]
        assert_the_clock_counts_only_the_calling_threads_work();
    }

    /// The clock is the calling thread's own: neither the wall clock, which runs on while the
    /// thread sleeps, nor the process's, which other threads' work adds to.
    #[cfg(target_os = "linux")]
    fn assert_the_clock_counts_only_the_calling_threads_work() {
        let spin = std::time::Duration::from_millis(300);
        let t0 = thread_cpu_time();
        std::thread::sleep(spin);
        let slept = thread_cpu_time() - t0;
        assert!(
            slept < spin / 3,
            "sleeping {spin:?} cost {slept:?}: the clock is not the thread's CPU time"
        );
        // A sibling works for 300 ms of its own CPU (or ten seconds, on a clock that never moves)
        // while this thread waits for it.
        let t0 = thread_cpu_time();
        std::thread::spawn(move || {
            let start = thread_cpu_time();
            let wall = std::time::Instant::now();
            let mut sum = 0_u64;
            while thread_cpu_time() - start < spin && wall.elapsed() < spin * 33 {
                sum = std::hint::black_box(sum.wrapping_add(1));
            }
        })
        .join()
        .expect("the sibling spins");
        let waited = thread_cpu_time() - t0;
        assert!(
            waited < spin / 3,
            "waiting on a sibling's {spin:?} of work cost {waited:?}: the clock counts other threads"
        );
    }

    #[test]
    fn nested_list_cost_grows_linearly_with_depth() {
        // Nested lists cost about 160 µs per level in a debug build: linear, but too slow at
        // 20k levels for a fixed bound. Quadrupling the depth must not much more than
        // quadruple the cost; a quadratic parse would multiply it by 16.
        let list =
            |depth: usize| format!("![ok](/work/ok.png)\n\n{}x <b>y</b>", "- ".repeat(depth));
        let (shallow, deep) = (list(2_500), list(10_000));
        let _ = parse_cost(&shallow);
        let ratio = parse_cost(&deep).as_secs_f64() / parse_cost(&shallow).as_secs_f64();
        assert!(ratio < 8.0, "4x the nesting cost {ratio:.1}x the time");
    }

    /// The least CPU time of three readings of `reply`, which other work on the machine can only
    /// add to.
    fn least_parse_cost(reply: &str) -> f64 {
        (0..3)
            .map(|_| parse_cost(reply).as_secs_f64())
            .fold(f64::INFINITY, f64::min)
    }

    /// Quadrupling the reply `unit` repeated must not much more than quadruple the cost of reading
    /// it; a quadratic reader multiplies it by sixteen.
    fn assert_reads_in_linear_time(unit: &str) {
        let reply =
            |bytes: usize| format!("![ok](/work/ok.png)\n\n{}", unit.repeat(bytes / unit.len()));
        let ratio =
            least_parse_cost(&reply(32 * 1024)) / least_parse_cost(&reply(8 * 1024)).max(1e-4);
        assert!(
            ratio < 9.0,
            "4x the reply {unit:?} cost {ratio:.1}x the CPU time"
        );
    }

    #[test]
    fn emphasis_shapes_cost_grows_linearly_with_the_reply() {
        // Every closing marker looked back over every sequence, and every match moved the
        // sequences after it: 128 KB of `~~a~~` cost 95 s in a debug build, and 8 to 12 s for the
        // others. They now cost 3 to 7 s there, which is linear.
        for unit in ["~~a~~", "~a~", "*a*", "a_ "] {
            assert_reads_in_linear_time(unit);
        }
    }

    #[test]
    fn list_item_shapes_cost_grows_linearly_with_the_reply() {
        // An item that never ends before the next begins nests every list in the previous one,
        // and each item looked at every list still open: 15 s for 128 KB of ```- ``` ``` lines.
        for unit in ["- ```\n", "- a\n- ```\n"] {
            assert_reads_in_linear_time(unit);
        }
    }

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
                vec!["/work/light.png"],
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
            // Where a flat reading of the tags and an HTML tree disagree.
            (
                "<template></select><img src=\"/work/a.png\"></template>",
                vec![],
            ),
            (
                "<select></template><img src=\"/work/a.png\"></select>",
                vec![],
            ),
            (
                "<template><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></template><img src=\"/work/shown.png\">",
                vec!["/work/shown.png"],
            ),
            (
                "<div><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></div><img src=\"/work/shown.png\">",
                vec!["/work/shown.png"],
            ),
            (
                "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/one.png\"><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/two.png\"><img src=\"/work/shown.png\"></picture>",
                vec!["/work/shown.png"],
            ),
            (
                "<picture><img src=\"/work/light.png\"><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></picture>",
                vec!["/work/light.png"],
            ),
            // The page shows this one, but each tag here is a part of the reply, and the first
            // leaves the parser inside a `<select>`.
            (
                "<select><input><img src=\"/work/after.png\"></select>",
                vec![],
            ),
            (
                "<div><select><input><img src=\"/work/after.png\"></select></div>",
                vec!["/work/after.png"],
            ),
            // An authored variant takes the slot without being read.
            (
                "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"><img src=\"/work/light.png\" data-dark-src=\"/work/authored.png\"></picture>",
                vec!["/work/light.png"],
            ),
            // Raw HTML left open where the next part of the reply begins.
            (
                "<div><!--\n\n<template>\n\n<div>--><img src=\"/work/a.png\">",
                vec![],
            ),
            ("a <!x><img src=\"/work/a.png\">", vec![]),
            ("[^n]: ![a](/work/a.png)[^n]", vec![]),
            // Left open at the end of the reply, as while it streams, hides nothing earlier.
            ("![a](/work/a.png)\n\n<!-- unfinished", vec!["/work/a.png"]),
        ] {
            assert_eq!(image_paths(markdown, false), paths, "{markdown}");
        }
    }

    /// The review's cases: markup an HTML parser builds differently from a flat reading of tags.
    const TREE_CASES: &[&str] = &[
        "<template></select><img src=\"/work/a.png\"></template>",
        "<select></template><img src=\"/work/a.png\"></select>",
        "<template><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></template><img src=\"/work/shown.png\">",
        "<div><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></div><img src=\"/work/shown.png\">",
        "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/one.png\"><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/two.png\"><img src=\"/work/shown.png\"></picture>",
        "<picture><img src=\"/work/light.png\"><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"></picture>",
        "<picture><source media=\"(prefers-color-scheme: light)\" srcset=\"/work/day.png\"><img src=\"/work/first.png\"><img src=\"/work/second.png\"><source media=\"( PREFERS-COLOR-SCHEME : Dark )\" srcset=\" /work/night.png 2x, /work/other.png 3x\"></picture>",
        "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"javascript:x\"><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/later.png\"><img src=\"/work/shown.png\"></picture>",
        "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"C:\\work\\dark.png\"><img src=\"C:\\work\\light.png\"></picture>",
        "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"/work/dark.png\"><div><img src=\"/work/nested.png\"></div></picture>",
        "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\",/work/dark.png\"><img></picture>",
        "<select><input><img src=\"/work/a.png\"></select>",
        "<select><select><img src=\"/work/a.png\">",
        "<template><template></template><img src=\"/work/a.png\"></template>",
        "<noscript><img src=\"/work/a.png\"></noscript>",
        "<image src=\"/work/a.png\">",
        "<svg><img src=\"/work/a.png\"></svg>",
        "<table><img src=\"/work/fostered.png\"><tr><td><img src=\"/work/cell.png\">",
        "<table><select><tr><img src=\"/work/a.png\">",
        "<frameset><img src=\"/work/a.png\">",
        "<plaintext>\n\n![a](/work/a.png)",
        "<textarea>\n\n![a](/work/a.png)",
        "<template>\n\n![a](/work/a.png)\n\n</template>\n\n![b](/work/b.png)",
        "<select>\n\n![a](/work/a.png)\n\n</select>\n\n![b](/work/b.png)",
        "<div>\n\n![a](/work/a.png)",
        "<b><p></b><img src=\"/work/adopted.png\">",
        // Raw HTML left open where the next part begins. A later `<div>` keeps what would
        // close it raw: text is escaped.
        "<div><!--\n\n<template>\n\n<div>--><img src=\"/work/a.png\">",
        "<div><a title=\"\n\n<template>\n\n<div>\"><img src=\"/work/a.png\">",
        "> <div><!--\n\n<template>\n\n<div>--><img src=\"/work/a.png\">",
        "<div><select><style><!--</style>\n\n<template>\n\n<div>--></select><img src=\"/work/a.png\">",
        "<html><script><b></noscript>\n\n</script><img src=\"/work/a.png\">",
        // A column group, which a fragment in a `<template>` can open on its own.
        "<col><img src=\"/work/a.png\">",
        "a <!x><img src=\"/work/a.png\">",
        "[^n]: ![a](/work/a.png)[^n]",
        "[^n]: ![a](/work/a.png)",
        "x[^n]\n\n[^n]: ![a](/work/a.png)",
        "x[^m]\n\n[^m]: [^n]\n\n[^n]: ![a](/work/a.png)",
        "[^m]: [^n]\n\n[^n]: ![a](/work/a.png)",
        // Footnotes render in the order they are referred to, after the reply.
        "x[^n][^m]\n\n[^m]: <div><template>\n\n    <div>--><img src=\"/work/a.png\">\n\n[^n]: <div><!--",
        // A picture's sources are dropped with their content.
        "<svg><picture><source><foreignObject><img src=\"/work/a.png\">",
    ];

    /// Pieces a generated reply is made of; `#` is replaced by the piece's position, so each
    /// image names its own file.
    const PIECES: &[&str] = &[
        "<template>",
        "</template>",
        "<select>",
        "</select>",
        "<option>",
        "<input>",
        "<picture>",
        "<picture>",
        "</picture>",
        "<div>",
        "</div>",
        "<p>",
        "</p>",
        "<table>",
        "</table>",
        "<tr>",
        "<td>",
        "<caption>",
        "<colgroup>",
        "<svg>",
        "</svg>",
        "<math>",
        "</math>",
        "<a href=x>",
        "</a>",
        "<b>",
        "</b>",
        "<form>",
        "<button>",
        "<ul>",
        "<li>",
        "<h2>",
        "<noscript>",
        "</noscript>",
        "<script>",
        "</script>",
        "<style>",
        "</style>",
        "<textarea>",
        "</textarea>",
        "<title>",
        "</title>",
        "<iframe>",
        "</iframe>",
        "<plaintext>",
        "<frameset>",
        "<body>",
        "<head>",
        "<html>",
        "<video>",
        "</br>",
        "<img src=\"/g/#.png\">",
        "<img src=\"/g/#.png\">",
        "<image src=\"/g/#.png\">",
        "<source media=\"(prefers-color-scheme: dark)\" srcset=\"/g/#.png\">",
        "<source media=\"(prefers-color-scheme: light)\" srcset=\"/g/#.png 2x\">",
        "![m](/g/#.png)",
        " text ",
        "\n",
        "\n\n",
        "\n\n",
        "<!--",
        "-->",
        "<a title=\"",
        "<div x='",
        "\">",
        "'>",
        "<?",
        "<![CDATA[",
        "<!x",
        "</",
        "<t3-end>",
        "\n> ",
        "\n- ",
        "\n    ",
        "\n```\n",
        "`",
        "[^n]",
        "\n\n[^n]: ",
        // Foreign content, selects, raw text and what breaks out of them.
        "<svg><style>",
        "<math><style>",
        "<select><style>",
        "<b><textarea></style>",
        "</select><textarea></style>",
        "<!-- </textarea>",
        "</textarea><img src=\"/g/#.png\"> -->",
        "<select></textarea>",
        "<font color=x>",
        "<br>",
        "<foreignObject>",
        "<mi>",
        "<desc>",
        "<annotation-xml encoding=text/html>",
        "<script><!--",
        "</title>\n\n",
        "<svg/>",
        "<keygen>",
        "<optgroup>",
        // What the guest page itself hides.
        "<img hidden src=\"/g/#.png\">",
        "<span hidden>",
        "</span>",
        "<code>",
        "</code>",
        "<audio>",
        "<details>",
        "<summary>",
        "</details>",
        "[",
        "](/g/notes.md)",
        "](https://example.com)",
        "| a |\n|---|\n| ",
        "**",
        "*",
        "$",
        "\n---\n",
        "\n- [ ] ",
        "\r\n",
        "&lt;",
        "&",
    ];

    fn generated() -> Vec<String> {
        // A fixed linear congruential generator: the same replies on every run.
        let mut state = 0x2545_f491_u64;
        let mut next = move |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % bound
        };
        (0..6000)
            .map(|_| {
                (0..2 + next(10))
                    .map(|at| PIECES[next(PIECES.len())].replace('#', &at.to_string()))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_reply_shows_the_images_typescript_says_it_shows() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .expect("repository root");
        let cases: Vec<String> = TREE_CASES
            .iter()
            .chain(RAW_STATE_CASES)
            .map(|case| (*case).to_owned())
            .chain(generated())
            .collect();
        let mut node = std::process::Command::new("node")
            .args(["--input-type=module", "-e", ORACLE])
            .current_dir(repo)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("Node is required for current TypeScript parity");
        let stdin = node.stdin.take().expect("stdin");
        serde_json::to_writer(stdin, &cases).expect("corpus");
        let output = node.wait_with_output().expect("oracle");
        // Name the cause if the oracle fails (killed under memory pressure, a module error).
        assert!(
            output.status.success(),
            "the TypeScript oracle failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let expected: Vec<Option<Vec<String>>> =
            serde_json::from_slice(&output.stdout).expect("oracle JSON");
        assert_eq!(expected.len(), cases.len());
        // Never an image TypeScript does not show, and the same images wherever the reply can be
        // read as one string of HTML. The guest media route then keeps only some of them.
        let mut compared = 0;
        let differences: Vec<_> = cases
            .iter()
            .zip(&expected)
            .filter_map(|(case, expected)| Some((case, typescript_paths(case), expected.as_ref()?)))
            .filter(|(_, actual, expected)| {
                compared += usize::from(actual.is_some());
                actual.as_ref().is_some_and(|actual| actual != *expected)
            })
            .collect();
        assert!(
            differences.is_empty(),
            "{} of {} differ (reply, Rust, TypeScript): {:#?}",
            differences.len(),
            cases.len(),
            &differences[..differences.len().min(12)]
        );
        // The refusal is the exception, so most replies are compared image for image.
        assert!(compared > cases.len() / 2, "{compared} of {}", cases.len());
    }

    const ORACLE: &str = r#"
import { pathToFileURL } from "node:url";
const load = (file) => import(pathToFileURL(`${process.cwd()}/packages/shared/src/${file}`).href);
const { chatMarkdownImageSources } = await load("markdownPipeline.ts");
const { markdownDestinationHostPath } = await load("markdownLinks.ts");
const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
const cases = JSON.parse(Buffer.concat(chunks).toString("utf8"));
// parse5's tree conversion throws on a few shapes; TypeScript then authorizes nothing.
console.log(JSON.stringify(cases.map((markdown) => {
  try {
    return chatMarkdownImageSources(markdown).map(markdownDestinationHostPath).filter((path) => path !== null);
  } catch {
    return null;
  }
})));
"#;
}
