// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A document read into blocks and inline text, for any renderer to lay
//! out: what each piece is (a heading, a link, code), not how it looks.
//! Every block knows the source lines it came from, so a renderer can keep
//! the text and its source lined up.

use crate::code;
use comrak::nodes::{AlertType, ListDelimType, ListType, NodeValue, TableAlignment};
use comrak::{Anchorizer, Arena, Node, parse_document};
use std::borrow::Cow;

/// How deeply blocks, or inline text, may nest before the rest is kept as
/// plain text. Hostile files can nest thousands deep, which would overflow
/// the stack; nothing real comes near this.
const MAX_DEPTH: usize = 64;

/// A Markdown+ document.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Document {
    /// The `---` header, if it has one.
    pub front_matter: Option<FrontMatter>,
    pub blocks: Vec<Block>,
    /// Its links, in order. [`Inline::LinkStart`] indexes them.
    pub links: Vec<Link>,
}

/// Where a link goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Link {
    /// The target, as written: a URL, a path, or for a wiki link, a note's
    /// name (`Trip plan#Day 2`), which [`crate::links::WikiIndex`] finds.
    pub url: String,
    /// It's a wiki link, `[[…]]`.
    pub wiki: bool,
}

/// The `---` header: `key: value` lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrontMatter {
    /// Its text, between the `---` lines.
    pub text: String,
    /// The 1-based source lines (first, last) it came from, `---` lines
    /// and all; its text starts on the line after the first.
    pub lines: (usize, usize),
}

impl FrontMatter {
    /// Its `key: value` lines, values trimmed; other lines are left out.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.text.lines().filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (!key.is_empty() && !key.starts_with([' ', '\t', '-', '#']))
                .then(|| (key.trim(), value.trim()))
        })
    }

    /// The value of `key`, read as YAML reads a one-line value: in double
    /// quotes, its escapes (`\"`, `\\`, `\n`, `\u00e9`…) read; in single
    /// quotes, `''` read as `'`. Borrowed when it has none.
    pub fn get(&self, key: &str) -> Option<Cow<'_, str>> {
        let (_, value) = self.fields().find(|(k, _)| *k == key)?;
        if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            return Some(double_quoted(inner));
        }
        if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            return Some(if inner.contains("''") {
                Cow::Owned(inner.replace("''", "'"))
            } else {
                Cow::Borrowed(inner)
            });
        }
        Some(Cow::Borrowed(value))
    }
}

/// A double-quoted YAML value's text, between its quotes, with its escapes
/// read. An escape YAML doesn't have is kept as written.
fn double_quoted(inner: &str) -> Cow<'_, str> {
    if !inner.contains('\\') {
        return Cow::Borrowed(inner);
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = chars.next() else {
            out.push('\\');
            break;
        };
        let simple = match e {
            '0' => Some('\0'),
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            't' | '\t' => Some('\t'),
            'n' => Some('\n'),
            'v' => Some('\u{b}'),
            'f' => Some('\u{c}'),
            'r' => Some('\r'),
            'e' => Some('\u{1b}'),
            ' ' | '"' | '/' | '\\' => Some(e),
            'N' => Some('\u{85}'),
            '_' => Some('\u{a0}'),
            'L' => Some('\u{2028}'),
            'P' => Some('\u{2029}'),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            continue;
        }
        let digits = match e {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        let hex: String = chars.clone().take(digits).collect();
        let code =
            (digits > 0 && hex.len() == digits && hex.chars().all(|h| h.is_ascii_hexdigit()))
                .then(|| u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32))
                .flatten();
        match code {
            Some(c) => {
                out.push(c);
                chars.nth(digits - 1);
            }
            None => {
                out.push('\\');
                out.push(e);
            }
        }
    }
    Cow::Owned(out)
}

/// A block, and the 1-based source lines (first, last) it came from.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Block {
    pub kind: BlockKind,
    pub lines: (usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum BlockKind {
    Paragraph(Vec<Inline>),
    #[non_exhaustive]
    Heading {
        level: u8,
        text: Vec<Inline>,
        /// Its anchor, as GitHub makes them: `#getting-started`.
        slug: String,
    },
    Quote(Vec<Block>),
    /// GitHub's `> [!NOTE]`, or an Obsidian callout.
    #[non_exhaustive]
    Alert {
        kind: Alert,
        /// The title it was given, or its kind's name.
        title: Vec<Inline>,
        /// A callout that folds (`-` or `+` after its kind): whether it
        /// starts open.
        fold: Option<bool>,
        blocks: Vec<Block>,
    },
    #[non_exhaustive]
    List {
        /// The first number, for a numbered list.
        start: Option<usize>,
        /// `)` after the numbers rather than `.`.
        paren: bool,
        /// Its items aren't separated by blank lines.
        tight: bool,
        items: Vec<Item>,
    },
    /// Code; see [`code::is_mermaid`] for diagrams and [`code::is_math`]
    /// for math.
    #[non_exhaustive]
    Code {
        /// The fence's info string: `rust,ignore`.
        info: String,
        /// The language it names: `rust`.
        lang: String,
        text: String,
        /// The 1-based source line of its first line of code.
        first: usize,
    },
    /// Display math (`$$…$$`), as its TeX source.
    Math(String),
    /// HTML, as written; [`crate::html`] reads it.
    Html(String),
    /// HTML's `<details>`: a summary, and what opening it shows.
    #[non_exhaustive]
    Details {
        summary: Vec<Inline>,
        /// It starts open (`<details open>`).
        open: bool,
        blocks: Vec<Block>,
    },
    Rule,
    #[non_exhaustive]
    Table {
        align: Vec<Align>,
        /// The header row first.
        rows: Vec<Row>,
    },
    /// A paragraph of nothing but pictures (each maybe a link), and the
    /// paragraph as text, for a renderer that can't show them.
    #[non_exhaustive]
    Pictures {
        pictures: Vec<Picture>,
        text: Vec<Inline>,
    },
    #[non_exhaustive]
    Footnote {
        name: String,
        blocks: Vec<Block>,
    },
    Definitions(Vec<Definition>),
}

/// A term, and what it means.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Definition {
    /// `None` for more of what the term before it means.
    pub term: Option<Vec<Inline>>,
    /// The term's 1-based source line.
    pub line: usize,
    pub details: Vec<Block>,
}

/// An alert's kind: GitHub's five, then the rest of Obsidian's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Alert {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
    Abstract,
    Info,
    Todo,
    Success,
    Question,
    Failure,
    Danger,
    Bug,
    Example,
    Quote,
}

impl Alert {
    /// The kind an Obsidian callout's word names, aliases and all; a word
    /// Obsidian doesn't know reads as a note, as it does there.
    pub fn from_word(word: &str) -> Alert {
        match word.to_ascii_lowercase().as_str() {
            "tip" | "hint" => Alert::Tip,
            "important" => Alert::Important,
            "warning" | "attention" => Alert::Warning,
            "caution" => Alert::Caution,
            "abstract" | "summary" | "tldr" => Alert::Abstract,
            "info" => Alert::Info,
            "todo" => Alert::Todo,
            "success" | "check" | "done" => Alert::Success,
            "question" | "help" | "faq" => Alert::Question,
            "failure" | "fail" | "missing" => Alert::Failure,
            "danger" | "error" => Alert::Danger,
            "bug" => Alert::Bug,
            "example" => Alert::Example,
            "quote" | "cite" => Alert::Quote,
            _ => Alert::Note,
        }
    }

    /// The GitHub kind whose look it takes, for a renderer with only those.
    pub fn github(self) -> Alert {
        match self {
            Alert::Note | Alert::Info | Alert::Todo | Alert::Quote => Alert::Note,
            Alert::Tip | Alert::Success | Alert::Abstract | Alert::Example => Alert::Tip,
            Alert::Important | Alert::Question => Alert::Important,
            Alert::Warning => Alert::Warning,
            Alert::Caution | Alert::Failure | Alert::Danger | Alert::Bug => Alert::Caution,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Item {
    /// A task list item: done or not.
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
    /// Its 1-based first source line.
    pub line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Row {
    pub header: bool,
    pub cells: Vec<Vec<Inline>>,
    /// Its 1-based source line.
    pub line: usize,
}

/// Light or dark: the only one a picture is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Scheme {
    Light,
    Dark,
}

/// A picture to show: Markdown's `![alt](url)`, an `<img>` tag, or
/// Obsidian's `![[name]]`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Picture {
    /// Its address as written; for an embed, the file's name.
    pub url: String,
    /// Its alt text, formatting dropped.
    pub alt: String,
    /// The size asked for, in pixels (an `<img>` tag's, or an embed's
    /// `|300` or `|300x200`).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// It's an `<img>` tag.
    pub tag: bool,
    /// It's an Obsidian embed, found by name: see
    /// [`crate::links::WikiIndex`].
    pub wiki: bool,
    /// Shown only in light or dark mode: GitHub's `#gh-light-mode-only`
    /// and `#gh-dark-mode-only`.
    pub scheme: Option<Scheme>,
}

impl Picture {
    pub(crate) fn new(url: String, alt: String) -> Picture {
        Picture {
            scheme: scheme_of(&url),
            url,
            alt,
            width: None,
            height: None,
            tag: false,
            wiki: false,
        }
    }

    /// Whether it's shown in `dark` mode (or light).
    pub fn shown_in(&self, dark: bool) -> bool {
        match self.scheme {
            Some(Scheme::Dark) => dark,
            Some(Scheme::Light) => !dark,
            None => true,
        }
    }
}

/// A run of inline text, or a mark in it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Inline {
    Text(String, Style),
    /// A hard line break.
    Break,
    /// The text up to the next `LinkEnd` links to [`Document::links`]`[id]`.
    LinkStart(usize),
    LinkEnd,
    /// A picture in a line of text, which a renderer may show as its alt.
    #[non_exhaustive]
    Image {
        picture: Picture,
        style: Style,
    },
    /// `[^name]`.
    FootnoteRef(String),
}

/// What a run of text is, for a renderer to style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    /// `==marked==`.
    pub highlight: bool,
    /// `||spoiler||`.
    pub spoiler: bool,
    /// Inline code (and `<kbd>` and the like).
    pub code: bool,
    /// `$math$`, kept as its source.
    pub math: bool,
    /// Inside a link.
    pub link: bool,
    /// Inside an HTML heading: its level.
    pub heading: u8,
}

/// The parser's options: what GitHub renders, plus what Obsidian adds
/// (callouts of any kind, which fold; wiki links, `[[Note|label]]`;
/// embedded pictures, `![[shot.png|300]]`; `==highlights==`). Obsidian's
/// additions are text GitHub would show as written, so reading both changes
/// almost nothing written for GitHub: 24 of 10,325 READMEs and notes.
pub fn options() -> comrak::Options<'static> {
    let mut options = comrak::Options::default();
    let ext = &mut options.extension;
    ext.strikethrough = true;
    ext.table = true;
    ext.autolink = true;
    ext.tasklist = true;
    ext.footnotes = true;
    ext.alerts = true;
    ext.math_dollars = true;
    ext.description_lists = true;
    ext.front_matter_delimiter = Some("---".into());
    ext.wikilinks_title_after_pipe = true;
    ext.highlight = true;
    options
}

/// Reads `md`, written for GitHub or Obsidian.
pub fn parse(md: &str) -> Document {
    let arena = Arena::new();
    let root = parse_document(&arena, md, &options());
    let mut r = Reader {
        lines: md.split('\n').collect(),
        doc: Document::default(),
        anchors: Anchorizer::new(),
        depth: 0,
    };
    let children: Vec<_> = root.children().collect();
    r.doc.blocks = r.sequence(&children, &mut 0, false);
    r.doc
}

/// The text of a node's descendants with formatting dropped (alt text).
pub fn plain_text(node: Node<'_>) -> String {
    let mut s = String::new();
    for d in node.descendants().skip(1) {
        match &d.data().value {
            NodeValue::Text(t) => s.push_str(t),
            NodeValue::Code(c) => s.push_str(&c.literal),
            NodeValue::SoftBreak | NodeValue::LineBreak => s.push(' '),
            _ => {}
        }
    }
    s
}

/// The text of inline runs with formatting dropped.
pub fn inline_text(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for i in inlines {
        match i {
            Inline::Text(t, _) => s.push_str(t),
            Inline::Break => s.push(' '),
            Inline::Image { picture, .. } => s.push_str(&picture.alt),
            _ => {}
        }
    }
    s
}

/// The scheme a picture's address asks for, GitHub's way.
fn scheme_of(url: &str) -> Option<Scheme> {
    if url.ends_with("#gh-dark-mode-only") {
        Some(Scheme::Dark)
    } else if url.ends_with("#gh-light-mode-only") {
        Some(Scheme::Light)
    } else {
        None
    }
}

/// Whether a file's name makes it a picture, for an embed.
fn is_picture_name(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some(
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "svg"
                | "bmp"
                | "avif"
                | "heic"
                | "tif"
                | "tiff"
        )
    )
}

/// An embed's `|300` or `|300x200`: the size asked for.
fn embed_size(label: &str) -> Option<(u32, Option<u32>)> {
    let (w, h) = match label.split_once('x') {
        Some((w, h)) => (w, Some(h.trim().parse().ok()?)),
        None => (label, None),
    };
    Some((w.trim().parse().ok()?, h))
}

/// A node's own text: a text node's, or its descendants'.
/// What a title's read after, for it not to start a line.
pub(crate) const TITLE_LEAD: &str = "a ";

/// The first line of one of GitHub's alerts, past its `[!NOTE]`: whether it
/// folds, as an Obsidian callout's `-` or `+` says, and its title with
/// where in the line that starts.
#[allow(clippy::type_complexity)]
pub(crate) fn alert_header<'a>(
    lines: &[&'a str],
    alert: Node<'_>,
) -> Option<(Option<bool>, Option<(usize, &'a str)>)> {
    let pos = alert.data().sourcepos.start;
    let line = lines.get(pos.line.checked_sub(1)?)?;
    let from = pos.column.checked_sub(1)?;
    let mark = from + line.get(from..)?.find("[!")?;
    let after = mark + line[mark..].find(']')? + 1;
    let fold = match line[after..].bytes().next() {
        Some(b'-') => Some(false),
        Some(b'+') => Some(true),
        _ => None,
    };
    let rest = &line[after + usize::from(fold.is_some())..];
    let title = rest.trim_start();
    let at = line.len() - title.len();
    let title = title.trim_end();
    Some((fold, (!title.is_empty()).then_some((at, title))))
}

fn node_text(node: Node<'_>) -> String {
    match &node.data().value {
        NodeValue::Text(t) => t.to_string(),
        NodeValue::Code(c) => c.literal.clone(),
        _ => plain_text(node),
    }
}

/// What a raw HTML block does to `<details>`.
enum Fold {
    /// Opens one that a later block closes: its summary, whether it starts
    /// open, and the HTML after its summary.
    Opens(Vec<Inline>, bool, String),
    /// Closes the open one: the HTML before, and after.
    Closes(String, String),
}

struct Reader<'a> {
    /// The source, by line.
    lines: Vec<&'a str>,
    doc: Document,
    anchors: Anchorizer,
    depth: usize,
}

impl Reader<'_> {
    fn blocks(&mut self, node: Node<'_>) -> Vec<Block> {
        let children: Vec<_> = node.children().collect();
        self.sequence(&children, &mut 0, false)
    }

    /// Blocks from `nodes[*i..]`, a `<details>` that opens in one raw HTML
    /// block and closes in a later one taking those between. `inside`: in
    /// one, so stop where it closes.
    fn sequence(&mut self, nodes: &[Node<'_>], i: &mut usize, inside: bool) -> Vec<Block> {
        let mut out = Vec::new();
        while let Some(&node) = nodes.get(*i) {
            *i += 1;
            let pos = node.data().sourcepos;
            if let NodeValue::HtmlBlock(html) = &node.data().value
                && self.depth < MAX_DEPTH
            {
                match fold(&html.literal, inside) {
                    Some(Fold::Opens(summary, open, rest)) => {
                        let mut blocks = Vec::new();
                        if !rest.trim().is_empty() {
                            blocks.push(Block {
                                kind: BlockKind::Html(rest),
                                lines: (pos.start.line, pos.end.line),
                            });
                        }
                        self.depth += 1;
                        blocks.extend(self.sequence(nodes, i, true));
                        self.depth -= 1;
                        let end = nodes
                            .get(i.saturating_sub(1))
                            .map_or(pos.end.line, |n| n.data().sourcepos.end.line);
                        out.push(Block {
                            kind: BlockKind::Details {
                                summary,
                                open,
                                blocks,
                            },
                            lines: (pos.start.line, end.max(pos.end.line)),
                        });
                        continue;
                    }
                    Some(Fold::Closes(before, after)) => {
                        let lines = (pos.start.line, pos.end.line);
                        if !before.trim().is_empty() {
                            out.push(Block {
                                kind: BlockKind::Html(before),
                                lines,
                            });
                        }
                        if !after.trim().is_empty() {
                            // What follows belongs outside: hand it back.
                            // (Rare; kept as a block of its own.)
                            out.push(Block {
                                kind: BlockKind::Html(after),
                                lines,
                            });
                        }
                        return out;
                    }
                    None => {}
                }
            }
            self.block(node, &mut out);
        }
        out
    }

    fn block(&mut self, node: Node<'_>, out: &mut Vec<Block>) {
        let pos = node.data().sourcepos;
        let lines = (pos.start.line, pos.end.line);
        if self.depth >= MAX_DEPTH {
            let text = plain_text(node);
            out.push(Block {
                kind: BlockKind::Paragraph(vec![Inline::Text(text, Style::default())]),
                lines,
            });
            return;
        }
        self.depth += 1;
        let kind = self.block_kind(node, out);
        self.depth -= 1;
        if let Some(kind) = kind {
            out.push(Block { kind, lines });
        }
    }

    /// The block `node` is, or `None` where it's nothing, or its children
    /// were added to `out` in its place.
    fn block_kind(&mut self, node: Node<'_>, out: &mut Vec<Block>) -> Option<BlockKind> {
        let ast = node.data();
        Some(match &ast.value {
            NodeValue::FrontMatter(text) => {
                // Past the opening `---`, up to the closing one.
                let body: Vec<&str> = text
                    .lines()
                    .skip(1)
                    .take_while(|l| l.trim_end() != "---")
                    .collect();
                self.doc.front_matter = Some(FrontMatter {
                    text: body.join("\n"),
                    lines: (ast.sourcepos.start.line, ast.sourcepos.end.line),
                });
                return None;
            }
            NodeValue::Paragraph => {
                if let Some(math) = display_math(node) {
                    BlockKind::Math(math)
                } else {
                    match self.pictures(node) {
                        Some(pictures) => BlockKind::Pictures {
                            pictures,
                            text: self.inlines(node),
                        },
                        None => BlockKind::Paragraph(self.inlines(node)),
                    }
                }
            }
            NodeValue::MathBlock(m) => BlockKind::Math(m.literal.clone()),
            NodeValue::Heading(h) => {
                let text = self.inlines(node);
                BlockKind::Heading {
                    level: h.level,
                    slug: self.anchors.anchorize(&plain_text(node)),
                    text,
                }
            }
            NodeValue::BlockQuote | NodeValue::MultilineBlockQuote(_) => {
                if let Some(callout) = self.callout(node) {
                    callout
                } else {
                    BlockKind::Quote(self.blocks(node))
                }
            }
            NodeValue::Alert(alert) => {
                let kind = match alert.alert_type {
                    AlertType::Tip => Alert::Tip,
                    AlertType::Important => Alert::Important,
                    AlertType::Warning => Alert::Warning,
                    AlertType::Caution => Alert::Caution,
                    // Any kind added later reads as a note.
                    _ => Alert::Note,
                };
                // comrak keeps an Obsidian fold in the title, and undoes its
                // escapes: both are read from the source.
                let (fold, title) = alert_header(&self.lines, node).unwrap_or_default();
                let title = match title {
                    Some((_, title)) => self.title(title),
                    None => vec![Inline::Text(
                        alert.alert_type.default_title().to_string(),
                        Style::default(),
                    )],
                };
                BlockKind::Alert {
                    kind,
                    title,
                    fold,
                    blocks: self.blocks(node),
                }
            }
            NodeValue::List(list) => {
                let items = node
                    .children()
                    .map(|item| Item {
                        task: match &item.data().value {
                            NodeValue::TaskItem(t) => Some(t.symbol.is_some()),
                            _ => None,
                        },
                        line: item.data().sourcepos.start.line,
                        blocks: self.blocks(item),
                    })
                    .collect();
                BlockKind::List {
                    start: (list.list_type == ListType::Ordered).then_some(list.start),
                    paren: list.delimiter == ListDelimType::Paren,
                    tight: list.tight,
                    items,
                }
            }
            NodeValue::CodeBlock(c) => BlockKind::Code {
                lang: code::language(&c.info).to_string(),
                info: c.info.clone(),
                text: c.literal.clone(),
                first: ast.sourcepos.start.line + usize::from(c.fenced),
            },
            NodeValue::HtmlBlock(html) => match closed_details(&html.literal) {
                Some((summary, open, body)) => BlockKind::Details {
                    summary,
                    open,
                    blocks: if body.trim().is_empty() {
                        Vec::new()
                    } else {
                        vec![Block {
                            kind: BlockKind::Html(body),
                            lines: (ast.sourcepos.start.line, ast.sourcepos.end.line),
                        }]
                    },
                },
                None => BlockKind::Html(html.literal.clone()),
            },
            NodeValue::ThematicBreak(_) => BlockKind::Rule,
            NodeValue::Table(table) => BlockKind::Table {
                align: table
                    .alignments
                    .iter()
                    .map(|a| match a {
                        TableAlignment::Left => Align::Left,
                        TableAlignment::Center => Align::Center,
                        TableAlignment::Right => Align::Right,
                        TableAlignment::None => Align::None,
                    })
                    .collect(),
                rows: node
                    .children()
                    .map(|row| Row {
                        header: matches!(row.data().value, NodeValue::TableRow(ref r) if r.header),
                        line: row.data().sourcepos.start.line,
                        cells: row.children().map(|cell| self.inlines(cell)).collect(),
                    })
                    .collect(),
            },
            NodeValue::FootnoteDefinition(def) => BlockKind::Footnote {
                name: def.name.clone(),
                blocks: self.blocks(node),
            },
            NodeValue::DescriptionList => {
                let mut defs = Vec::new();
                for item in node.children() {
                    let mut term = None;
                    let mut line = item.data().sourcepos.start.line;
                    let mut details = Vec::new();
                    for part in item.children() {
                        match part.data().value {
                            NodeValue::DescriptionTerm => {
                                term = Some(self.inlines(part));
                                line = part.data().sourcepos.start.line;
                            }
                            NodeValue::DescriptionDetails => {
                                details.extend(self.blocks(part));
                            }
                            _ => {}
                        }
                    }
                    defs.push(Definition {
                        term,
                        line,
                        details,
                    });
                }
                BlockKind::Definitions(defs)
            }
            // Anything else: what's in it.
            _ => {
                let inner = self.blocks(node);
                out.extend(inner);
                return None;
            }
        })
    }

    /// An alert's title, which comrak keeps as written: its Markdown read,
    /// as words within a line, so one like `- this` isn't a list.
    fn title(&mut self, title: &str) -> Vec<Inline> {
        let arena = Arena::new();
        let line = format!("{TITLE_LEAD}{title}");
        let root = parse_document(&arena, &line, &options());
        let Some(first) = root.first_child() else {
            return vec![Inline::Text(title.to_string(), Style::default())];
        };
        let mut title = self.inlines(first);
        strip_chars(&mut title, TITLE_LEAD.len());
        title.retain(|i| !matches!(i, Inline::Text(t, _) if t.is_empty()));
        title
    }

    /// An Obsidian callout: a quote whose first line is `[!kind]`, maybe
    /// `-` or `+` (it folds, closed or open), then a title.
    fn callout(&mut self, quote: Node<'_>) -> Option<BlockKind> {
        let first = quote.first_child()?;
        if !matches!(first.data().value, NodeValue::Paragraph) {
            return None;
        }
        let kids: Vec<_> = first.children().collect();
        let cut = kids
            .iter()
            .position(|k| matches!(k.data().value, NodeValue::SoftBreak | NodeValue::LineBreak))
            .unwrap_or(kids.len());
        let header: String = kids[..cut].iter().map(|k| node_text(k)).collect();
        let lead = header.len() - header.trim_start().len();
        let rest = header[lead..].strip_prefix("[!")?;
        let close = rest.find(']')?;
        let word = &rest[..close];
        if word.is_empty()
            || !word
                .chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }
        let after = &rest[close + 1..];
        let fold = match after.chars().next() {
            Some('-') => Some(false),
            Some('+') => Some(true),
            _ => None,
        };
        let marker = lead + 2 + close + 1 + usize::from(fold.is_some());

        // The title: the header's inline text past the marker.
        let mut title = Vec::new();
        for k in &kids[..cut] {
            self.inline(k, Style::default(), &mut title);
        }
        strip_chars(&mut title, marker);
        if let Some(Inline::Text(t, _)) = title.first_mut() {
            *t = t.trim_start().to_string();
        }
        title.retain(|i| !matches!(i, Inline::Text(t, _) if t.is_empty()));
        if title.is_empty() {
            let mut name = word.to_ascii_lowercase();
            if let Some(c) = name.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            title.push(Inline::Text(name, Style::default()));
        }

        // The body: the rest of the first paragraph, then the other blocks.
        let mut blocks = Vec::new();
        if cut + 1 < kids.len() {
            let mut text = Vec::new();
            self.inline_list(&kids[cut + 1..], Style::default(), &mut text);
            let pos = first.data().sourcepos;
            blocks.push(Block {
                kind: BlockKind::Paragraph(text),
                lines: ((pos.start.line + 1).min(pos.end.line), pos.end.line),
            });
        }
        let rest: Vec<_> = quote.children().skip(1).collect();
        blocks.extend(self.sequence(&rest, &mut 0, false));
        Some(BlockKind::Alert {
            kind: Alert::from_word(word),
            title,
            fold,
            blocks,
        })
    }

    /// The pictures in a paragraph of nothing but pictures (Markdown's,
    /// `<img>` tags or embeds, each maybe a link). `None` if it has
    /// anything else.
    fn pictures(&self, node: Node<'_>) -> Option<Vec<Picture>> {
        let mut pictures = Vec::new();
        let kids: Vec<_> = node.children().collect();
        for child in &kids {
            match &child.data().value {
                NodeValue::Image(link) => {
                    pictures.push(Picture::new(link.url.clone(), plain_text(child)))
                }
                // A linked image, and nothing else in the link.
                NodeValue::Link(_) if child.children().count() == 1 => {
                    let image = child.first_child()?;
                    let NodeValue::Image(link) = &image.data().value else {
                        return None;
                    };
                    pictures.push(Picture::new(link.url.clone(), plain_text(image)));
                }
                NodeValue::HtmlInline(tag) => match crate::html::inline_img(tag) {
                    Some(img) => {
                        let mut p = Picture::new(img.src, img.alt);
                        p.width = img.width;
                        p.height = img.height;
                        p.tag = true;
                        pictures.push(p);
                    }
                    None if crate::html::invisible(tag) => {}
                    None => return None,
                },
                // `![[shot.png]]`.
                NodeValue::WikiLink(_) => pictures.push(embed(child)?),
                NodeValue::Text(t) if t.trim().is_empty() => {}
                NodeValue::SoftBreak | NodeValue::LineBreak => {}
                _ => return None,
            }
        }
        (!pictures.is_empty()).then_some(pictures)
    }

    fn inlines(&mut self, node: Node<'_>) -> Vec<Inline> {
        let mut out = Vec::new();
        let depth = self.depth;
        self.depth = 0;
        let kids: Vec<_> = node.children().collect();
        self.inline_list(&kids, Style::default(), &mut out);
        self.depth = depth;
        out
    }

    fn inline_list(&mut self, nodes: &[Node<'_>], style: Style, out: &mut Vec<Inline>) {
        for &node in nodes {
            self.inline(node, style, out);
        }
    }

    fn inline(&mut self, node: Node<'_>, style: Style, out: &mut Vec<Inline>) {
        if self.depth >= MAX_DEPTH {
            out.push(Inline::Text(plain_text(node), style));
            return;
        }
        self.depth += 1;
        self.inline_inner(node, style, out);
        self.depth -= 1;
    }

    fn inline_inner(&mut self, node: Node<'_>, style: Style, out: &mut Vec<Inline>) {
        let with = |f: fn(&mut Style)| {
            let mut s = style;
            f(&mut s);
            s
        };
        match &node.data().value {
            NodeValue::Text(text) => out.push(Inline::Text(text.to_string(), style)),
            NodeValue::SoftBreak => out.push(Inline::Text(" ".into(), style)),
            NodeValue::LineBreak => out.push(Inline::Break),
            NodeValue::Code(c) => {
                out.push(Inline::Text(c.literal.clone(), with(|s| s.code = true)))
            }
            NodeValue::Math(m) => {
                out.push(Inline::Text(m.literal.clone(), with(|s| s.math = true)))
            }
            NodeValue::Emph(_) => self.children(node, with(|s| s.italic = true), out),
            NodeValue::Strong(_) => self.children(node, with(|s| s.bold = true), out),
            NodeValue::Strikethrough(_) => self.children(node, with(|s| s.strike = true), out),
            NodeValue::Underline | NodeValue::Insert => {
                self.children(node, with(|s| s.underline = true), out)
            }
            NodeValue::Highlight => self.children(node, with(|s| s.highlight = true), out),
            NodeValue::SpoileredText => self.children(node, with(|s| s.spoiler = true), out),
            NodeValue::Link(link) => {
                out.push(Inline::LinkStart(self.add_link(&link.url, false)));
                self.children(node, with(|s| s.link = true), out);
                out.push(Inline::LinkEnd);
            }
            NodeValue::WikiLink(link) => match embed(node) {
                Some(picture) => out.push(Inline::Image { picture, style }),
                // A note embedded reads as a link to it.
                None => {
                    out.push(Inline::LinkStart(self.add_link(&link.url, true)));
                    self.children(node, with(|s| s.link = true), out);
                    out.push(Inline::LinkEnd);
                }
            },
            NodeValue::Image(link) => out.push(Inline::Image {
                picture: Picture::new(link.url.clone(), plain_text(node)),
                style,
            }),
            NodeValue::FootnoteReference(r) => out.push(Inline::FootnoteRef(r.name.clone())),
            NodeValue::HtmlInline(html) => out.extend(crate::html::inline(html)),
            NodeValue::Raw(text) => out.push(Inline::Text(text.clone(), style)),
            // Paragraphs inside description terms and anything unexpected.
            _ => self.children(node, style, out),
        }
    }

    fn children(&mut self, node: Node<'_>, style: Style, out: &mut Vec<Inline>) {
        let kids: Vec<_> = node.children().collect();
        self.inline_list(&kids, style, out);
    }

    fn add_link(&mut self, url: &str, wiki: bool) -> usize {
        self.doc.links.push(Link {
            url: url.to_string(),
            wiki,
        });
        self.doc.links.len() - 1
    }
}

/// An embedded picture, `![[shot.png|300]]`, from its wiki link; `None`
/// for a link to anything but a picture.
fn embed(link: Node<'_>) -> Option<Picture> {
    let NodeValue::WikiLink(w) = &link.data().value else {
        return None;
    };
    if !w.embed || !is_picture_name(w.url.split('#').next().unwrap_or("")) {
        return None;
    }
    let label = plain_text(link);
    let mut p = Picture::new(w.url.clone(), String::new());
    p.wiki = true;
    match embed_size(&label) {
        Some((width, height)) => {
            p.width = Some(width);
            p.height = height;
        }
        None if label != w.url => p.alt = label,
        None => {}
    }
    Some(p)
}

/// A paragraph of nothing but `$$…$$`: its source.
fn display_math(node: Node<'_>) -> Option<String> {
    let mut math = None;
    for child in node.children() {
        match &child.data().value {
            NodeValue::Math(m) if m.display_math && math.is_none() => {
                math = Some(m.literal.clone())
            }
            NodeValue::Text(t) if t.trim().is_empty() => {}
            NodeValue::SoftBreak | NodeValue::LineBreak => {}
            _ => return None,
        }
    }
    math
}

/// Takes `n` characters off the front of inline text.
fn strip_chars(inlines: &mut Vec<Inline>, mut n: usize) {
    let mut i = 0;
    while n > 0 && i < inlines.len() {
        if let Inline::Text(t, _) = &mut inlines[i] {
            let count = t.chars().count();
            if count <= n {
                n -= count;
                inlines.remove(i);
                continue;
            }
            *t = t.chars().skip(n).collect();
            n = 0;
        }
        i += 1;
    }
}

/// A raw HTML block that opens a `<details>` and leaves it open, or (when
/// `inside` one) closes it.
fn fold(html: &str, inside: bool) -> Option<Fold> {
    let lower = html.to_ascii_lowercase();
    let opens = lower.matches("<details").count();
    let closes = lower.matches("</details").count();
    if opens > closes && lower.trim_start().starts_with("<details") {
        let (summary, open, rest) = crate::html::details(html)?;
        return Some(Fold::Opens(summary, open, rest));
    }
    if inside && closes > opens {
        let at = lower.find("</details")?;
        let end = html[at..].find('>').map_or(html.len(), |e| at + e + 1);
        return Some(Fold::Closes(
            html[..at].to_string(),
            html[end..].to_string(),
        ));
    }
    None
}

/// A raw HTML block that's a whole `<details>`, opened and closed: its
/// summary, whether it starts open, and the HTML inside.
fn closed_details(html: &str) -> Option<(Vec<Inline>, bool, String)> {
    let lower = html.to_ascii_lowercase();
    let trimmed = lower.trim_end();
    if !lower.trim_start().starts_with("<details")
        || !trimmed.ends_with("</details>")
        || lower.matches("<details").count() != 1
    {
        return None;
    }
    let (summary, open, rest) = crate::html::details(html)?;
    let at = rest.to_ascii_lowercase().rfind("</details")?;
    Some((summary, open, rest[..at].to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(style: Style, s: &str) -> Inline {
        Inline::Text(s.into(), style)
    }

    /// GitHub's own kinds fold as the rest of Obsidian's do.
    #[test]
    fn githubs_alerts_fold() {
        let md = "> [!warning]- Very **hot** \\*x\n> a\n\n> [!TIP]+\n> b\n\n> [!note] - a dash\n> c\n\n- > > [!note]-\r\n  > > d\r\n";
        let mut found = Vec::new();
        fn alerts(blocks: &[Block], found: &mut Vec<(Alert, Option<bool>, String)>) {
            for b in blocks {
                match &b.kind {
                    BlockKind::Alert {
                        kind, title, fold, ..
                    } => found.push((*kind, *fold, inline_text(title))),
                    BlockKind::Quote(blocks) => alerts(blocks, found),
                    BlockKind::List { items, .. } => {
                        items.iter().for_each(|i| alerts(&i.blocks, found))
                    }
                    _ => {}
                }
            }
        }
        alerts(&parse(md).blocks, &mut found);
        let found: Vec<_> = found.iter().map(|(k, f, t)| (*k, *f, t.as_str())).collect();
        assert_eq!(
            found,
            [
                (Alert::Warning, Some(false), "Very hot *x"),
                (Alert::Tip, Some(true), "Tip"),
                (Alert::Note, None, "- a dash"),
                (Alert::Note, Some(false), "Note"),
            ]
        );
    }

    #[test]
    fn reads_quoted_values_as_yaml_does() {
        let md = concat!(
            "---\n",
            "plain: a: b\n",
            "url: \"https://a.com/?q=\\\"x\\\"&p=C:\\\\dir\"\n",
            "lines: \"one\\ntwo\\ttab \\u00e9 \\x41 \\U0001F600 \\/\"\n",
            "odd: \"\\q \\u12 \\\"\n",
            "single: 'it''s \\n kept'\n",
            "---\n",
        );
        let fm = parse(md).front_matter.unwrap();
        assert!(matches!(fm.get("plain"), Some(Cow::Borrowed("a: b"))));
        assert_eq!(
            fm.get("url").as_deref(),
            Some("https://a.com/?q=\"x\"&p=C:\\dir")
        );
        assert_eq!(fm.get("lines").as_deref(), Some("one\ntwo\ttab é A 😀 /"));
        assert_eq!(fm.get("odd").as_deref(), Some("\\q \\u12 \\"));
        assert_eq!(fm.get("single").as_deref(), Some("it's \\n kept"));
        assert_eq!(fm.get("missing"), None);
    }

    #[test]
    fn reads_a_note() {
        let md = "---\nsupercapture: note\ntype: bookmark\nurl: \"https://x.io/\"\n---\n\n# Trip *plan*\n\nPack the **camera** and [the list](list.md).\n\n- [x] Day 1\n- [ ] Day 2\n\n```rust\nfn main() {}\n```\n";
        let doc = parse(md);
        let fm = doc.front_matter.as_ref().unwrap();
        assert_eq!(fm.get("type").as_deref(), Some("bookmark"));
        assert_eq!(fm.get("url").as_deref(), Some("https://x.io/"));
        assert_eq!(fm.lines, (1, 5));
        assert_eq!(fm.text.lines().next(), Some("supercapture: note"));
        assert_eq!(
            doc.links,
            [Link {
                url: "list.md".into(),
                wiki: false
            }]
        );
        let kinds: Vec<_> = doc.blocks.iter().map(|b| (b.lines, &b.kind)).collect();
        let italic = Style {
            italic: true,
            ..Style::default()
        };
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        let link = Style {
            link: true,
            ..Style::default()
        };
        let plain = Style::default();
        assert_eq!(
            kinds[0],
            (
                (7, 7),
                &BlockKind::Heading {
                    level: 1,
                    slug: "trip-plan".into(),
                    text: vec![text(plain, "Trip "), text(italic, "plan")],
                }
            )
        );
        assert_eq!(
            kinds[1].1,
            &BlockKind::Paragraph(vec![
                text(plain, "Pack the "),
                text(bold, "camera"),
                text(plain, " and "),
                Inline::LinkStart(0),
                text(link, "the list"),
                Inline::LinkEnd,
                text(plain, "."),
            ])
        );
        let BlockKind::List {
            start,
            tight,
            items,
            ..
        } = kinds[2].1
        else {
            panic!("{:?}", kinds[2]);
        };
        assert_eq!((*start, *tight), (None, true));
        assert_eq!(
            items.iter().map(|i| (i.task, i.line)).collect::<Vec<_>>(),
            [(Some(true), 11), (Some(false), 12)]
        );
        assert_eq!(
            kinds[3],
            (
                (14, 16),
                &BlockKind::Code {
                    info: "rust".into(),
                    lang: "rust".into(),
                    text: "fn main() {}\n".into(),
                    first: 15,
                }
            )
        );
    }

    #[test]
    fn reads_alerts_tables_pictures_and_footnotes() {
        let md = "> [!WARNING] Very *hot*\n> Hot.\n\n| a | b |\n|:--|--:|\n| 1 | `2` |\n\n[![logo](l.png)](x) <img src=b.svg width=20>\n\nSee[^n].\n\n[^n]: A note.\n";
        let doc = parse(md);
        let BlockKind::Alert {
            kind,
            title,
            blocks,
            fold,
        } = &doc.blocks[0].kind
        else {
            panic!()
        };
        assert_eq!(
            (*kind, inline_text(title).as_str(), blocks.len(), *fold),
            (Alert::Warning, "Very hot", 1, None)
        );
        let BlockKind::Table { align, rows } = &doc.blocks[1].kind else {
            panic!()
        };
        assert_eq!(align, &[Align::Left, Align::Right]);
        assert_eq!(
            rows.iter().map(|r| (r.header, r.line)).collect::<Vec<_>>(),
            [(true, 4), (false, 6)]
        );
        let code = Style {
            code: true,
            ..Style::default()
        };
        assert_eq!(rows[1].cells[1], [text(code, "2")]);
        let BlockKind::Pictures { pictures, .. } = &doc.blocks[2].kind else {
            panic!("{:?}", doc.blocks[2])
        };
        assert_eq!(
            pictures
                .iter()
                .map(|p| (p.url.as_str(), p.alt.as_str(), p.width))
                .collect::<Vec<_>>(),
            [("l.png", "logo", None), ("b.svg", "", Some(20))]
        );
        let BlockKind::Paragraph(p) = &doc.blocks[3].kind else {
            panic!()
        };
        assert_eq!(p[1], Inline::FootnoteRef("n".into()));
        assert!(matches!(&doc.blocks[4].kind, BlockKind::Footnote { name, .. } if name == "n"));
    }

    #[test]
    fn reads_obsidian_callouts_links_and_embeds() {
        let md = "> [!faq]- Why **not**?\n> Because.\n>\n> More.\n\nSee [[Trip plan#Day 2|the trip]] and ==this==.\n\n![[shot.png|300]]\n\nInline ![[logo.svg]] and ![[Other note]].\n";
        let doc = parse(md);
        let BlockKind::Alert {
            kind,
            title,
            fold,
            blocks,
        } = &doc.blocks[0].kind
        else {
            panic!("{:?}", doc.blocks[0])
        };
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        assert_eq!((*kind, *fold), (Alert::Question, Some(false)));
        assert_eq!(
            title,
            &[
                text(Style::default(), "Why "),
                text(bold, "not"),
                text(Style::default(), "?")
            ]
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0].kind,
            BlockKind::Paragraph(vec![text(Style::default(), "Because.")])
        );
        assert_eq!(
            doc.links[0],
            Link {
                url: "Trip plan#Day 2".into(),
                wiki: true
            }
        );
        let BlockKind::Paragraph(p) = &doc.blocks[1].kind else {
            panic!()
        };
        assert!(p.contains(&text(
            Style {
                highlight: true,
                ..Style::default()
            },
            "this"
        )));
        let BlockKind::Pictures { pictures, .. } = &doc.blocks[2].kind else {
            panic!("{:?}", doc.blocks[2])
        };
        assert_eq!(
            (
                pictures[0].url.as_str(),
                pictures[0].wiki,
                pictures[0].width
            ),
            ("shot.png", true, Some(300))
        );
        let BlockKind::Paragraph(p) = &doc.blocks[3].kind else {
            panic!("{:?}", doc.blocks[3])
        };
        assert!(
            matches!(&p[1], Inline::Image { picture, .. } if picture.url == "logo.svg" && picture.wiki)
        );
        // A note embedded is a link to it.
        assert!(p.iter().any(|i| matches!(i, Inline::LinkStart(_))));
        assert!(!inline_text(p).contains('!'));
    }

    #[test]
    fn reads_details_across_blocks() {
        let md = "<details open>\n<summary>More <b>here</b></summary>\n\nHidden *text*.\n\n- a\n\n</details>\n\nAfter.\n\n<details><summary>One</summary>Body</details>\n";
        let doc = parse(md);
        let BlockKind::Details {
            summary,
            open,
            blocks,
        } = &doc.blocks[0].kind
        else {
            panic!("{:?}", doc.blocks)
        };
        assert_eq!((inline_text(summary).as_str(), *open), ("More here", true));
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(doc.blocks[0].lines, (1, 8));
        assert!(matches!(&doc.blocks[1].kind, BlockKind::Paragraph(_)));
        let BlockKind::Details {
            summary,
            open,
            blocks,
        } = &doc.blocks[2].kind
        else {
            panic!("{:?}", doc.blocks[2])
        };
        assert_eq!((inline_text(summary).as_str(), *open), ("One", false));
        assert_eq!(blocks[0].kind, BlockKind::Html("Body".into()));
    }

    #[test]
    fn reads_display_math_and_picture_schemes() {
        let md = "$$\nE = mc^2\n$$\n\nInline $x$.\n\n![d](d.png#gh-dark-mode-only) ![l](l.png#gh-light-mode-only)\n";
        let doc = parse(md);
        assert_eq!(doc.blocks[0].kind, BlockKind::Math("\nE = mc^2\n".into()));
        assert!(matches!(&doc.blocks[1].kind, BlockKind::Paragraph(_)));
        let BlockKind::Pictures { pictures, .. } = &doc.blocks[2].kind else {
            panic!()
        };
        assert_eq!(pictures[0].scheme, Some(Scheme::Dark));
        assert!(pictures[0].shown_in(true) && !pictures[0].shown_in(false));
        assert!(pictures[1].shown_in(false) && !pictures[1].shown_in(true));
    }

    #[test]
    fn survives_deep_nesting() {
        let md = format!("{}x\n", "> ".repeat(500));
        let doc = parse(&md);
        assert_eq!(doc.blocks.len(), 1);
        let md = format!("{}x{}\n", "*".repeat(300), "*".repeat(300));
        parse(&md);
        let md = "<details>\n\n".repeat(200);
        parse(&md);
        let md = format!("{}x\n", "> [!note]\n".repeat(300));
        parse(&md);
    }
}
