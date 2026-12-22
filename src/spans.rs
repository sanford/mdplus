// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Where the marks in a document's text are in its source, for an editor
//! that shows the source as it reads: which bytes are bold, and which are
//! the `**` around them.

use comrak::nodes::NodeValue;
use comrak::{Arena, Node, parse_document};
use std::ops::Range;

/// What a [`Span`] of the source is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpanKind {
    Bold,
    Italic,
    Strike,
    /// `==marked==`.
    Highlight,
    /// `` `code` ``.
    Code,
    /// `$math$`, or `$$math$$`.
    Math,
    /// `[text](url)`, `[text][name]`, `<url>`, or an address by itself.
    #[non_exhaustive]
    Link {
        url: String,
    },
    /// `[[Note]]` or `[[Note|label]]`; `embed` for `![[Note]]`.
    #[non_exhaustive]
    WikiLink {
        url: String,
        embed: bool,
    },
    /// `![alt](url)`.
    #[non_exhaustive]
    Image {
        url: String,
    },
    /// `[^name]`.
    FootnoteRef(String),
    /// An HTML tag in a line of text. Its inside is all of it.
    Html,
    /// `\*`: its inside is the character that's escaped.
    Escape,
}

/// A stretch of inline source that's marked up. Both ranges are in bytes of
/// what was read, at character boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Span {
    pub kind: SpanKind,
    /// All of it, marks included.
    pub range: Range<usize>,
    /// What's shown of it: the words, without the marks around them (for a
    /// wiki link its label, or its target with none).
    pub inner: Range<usize>,
}

/// The inline marks of `md` and where they are, in order, an outer one
/// before what's in it. It reads what [`parse`](crate::parse) does.
///
/// Every span is checked against the source: a bold one starts and ends
/// with its marks. One whose place can't be told exactly is left out, so an
/// editor shows it as written rather than hide the wrong characters.
pub fn spans(md: &str) -> Vec<Span> {
    let mut options = crate::options();
    options.render.escaped_char_spans = true;
    let arena = Arena::new();
    let root = parse_document(&arena, md, &options);
    let mut lines = vec![0];
    lines.extend(
        md.bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .map(|(i, _)| i + 1),
    );
    let source = Source { md, lines };
    let mut found: Vec<Span> = root.descendants().filter_map(|n| source.span(n)).collect();
    // comrak keeps an alert's title as written: its marks are read apart.
    let text: Vec<&str> = md.split('\n').collect();
    for alert in root.descendants() {
        if !matches!(alert.data().value, NodeValue::Alert(_)) {
            continue;
        }
        let line = source.lines[alert.data().sourcepos.start.line.saturating_sub(1)];
        if let Some((_, Some((at, title)))) = crate::doc::alert_header(&text, alert) {
            let lead = crate::doc::TITLE_LEAD;
            let shift = |i: usize| i - lead.len() + line + at;
            found.extend(spans(&format!("{lead}{title}")).into_iter().map(|mut s| {
                s.range = shift(s.range.start)..shift(s.range.end);
                s.inner = shift(s.inner.start)..shift(s.inner.end);
                s
            }));
        }
    }
    // Footnotes are read last, wherever they're written.
    found.sort_by_key(|s| (s.range.start, std::cmp::Reverse(s.range.end)));
    found
}

struct Source<'a> {
    md: &'a str,
    /// Where each line starts.
    lines: Vec<usize>,
}

impl Source<'_> {
    /// The bytes a node came from, if they can be ones.
    fn range(&self, node: Node<'_>) -> Option<Range<usize>> {
        let pos = node.data().sourcepos;
        let start =
            self.lines.get(pos.start.line.checked_sub(1)?)? + pos.start.column.checked_sub(1)?;
        // Its last byte's column, from 1: one past it, from 0.
        let end = self.lines.get(pos.end.line.checked_sub(1)?)? + pos.end.column;
        self.md.get(start..end).filter(|s| !s.is_empty())?;
        Some(start..end)
    }

    fn span(&self, node: Node<'_>) -> Option<Span> {
        let data = node.data();
        // Only inline marks have a place worth finding.
        let marks: &[&str] = match &data.value {
            NodeValue::Strong(_) => &["**", "__"],
            NodeValue::Emph(_) => &["*", "_"],
            NodeValue::Strikethrough(_) => &["~~", "~"],
            NodeValue::Highlight => &["=="],
            NodeValue::Code(_)
            | NodeValue::Math(_)
            | NodeValue::Link(_)
            | NodeValue::WikiLink(_)
            | NodeValue::Image(_)
            | NodeValue::FootnoteReference(_)
            | NodeValue::HtmlInline(_)
            | NodeValue::Escaped => &[],
            _ => return None,
        };
        let range = self.range(node)?;
        let s = &self.md[range.clone()];
        // `n` bytes of marks before what's shown, and `m` after.
        let within =
            |n: usize, m: usize| (n + m <= s.len()).then(|| range.start + n..range.end - m);
        let (kind, inner) = match &data.value {
            NodeValue::Strong(_)
            | NodeValue::Emph(_)
            | NodeValue::Strikethrough(_)
            | NodeValue::Highlight => {
                let mark = marks
                    .iter()
                    .find(|m| s.starts_with(**m) && s.ends_with(**m))?;
                let kind = match &data.value {
                    NodeValue::Strong(_) => SpanKind::Bold,
                    NodeValue::Emph(_) => SpanKind::Italic,
                    NodeValue::Strikethrough(_) => SpanKind::Strike,
                    _ => SpanKind::Highlight,
                };
                (kind, within(mark.len(), mark.len())?)
            }
            NodeValue::Code(_) => {
                let n = run(s, '`');
                if n == 0 || run_back(s, '`') != n {
                    return None;
                }
                (SpanKind::Code, within(n, n)?)
            }
            NodeValue::Math(_) => {
                let n = run(s, '$');
                if n == 0 || run_back(s, '$') != n {
                    return None;
                }
                (SpanKind::Math, within(n, n)?)
            }
            NodeValue::Link(link) => {
                let inner = if s.starts_with('[') {
                    self.label(node, &range, 1)?
                } else if s.starts_with('<') && s.ends_with('>') {
                    within(1, 1)?
                } else if link.url.ends_with(s) {
                    range.clone()
                } else {
                    return None;
                };
                (
                    SpanKind::Link {
                        url: link.url.clone(),
                    },
                    inner,
                )
            }
            NodeValue::Image(link) => {
                if !s.starts_with("![") {
                    return None;
                }
                let inner = self.label(node, &range, 2)?;
                (
                    SpanKind::Image {
                        url: link.url.clone(),
                    },
                    inner,
                )
            }
            NodeValue::WikiLink(link) => {
                let n = if link.embed { "![[" } else { "[[" };
                if !s.starts_with(n) || !s.ends_with("]]") {
                    return None;
                }
                let inner = within(n.len(), 2)?;
                let label = self.md[inner.clone()].find('|').map_or(0, |i| i + 1);
                let kind = SpanKind::WikiLink {
                    url: link.url.clone(),
                    embed: link.embed,
                };
                (kind, inner.start + label..inner.end)
            }
            NodeValue::FootnoteReference(r) => {
                if !s.starts_with("[^") || !s.ends_with(']') {
                    return None;
                }
                (SpanKind::FootnoteRef(r.name.clone()), within(2, 1)?)
            }
            NodeValue::HtmlInline(_) => {
                if !s.starts_with('<') || !s.ends_with('>') {
                    return None;
                }
                (SpanKind::Html, range.clone())
            }
            NodeValue::Escaped => {
                if !s.starts_with('\\') || s.len() != 2 {
                    return None;
                }
                (SpanKind::Escape, within(1, 0)?)
            }
            _ => return None,
        };
        Some(Span { kind, range, inner })
    }

    /// The words between a link's or picture's brackets, which open with
    /// `open` bytes: up to the `]` after the last thing in them.
    fn label(&self, node: Node<'_>, range: &Range<usize>, open: usize) -> Option<Range<usize>> {
        let start = range.start + open;
        let end = match node.last_child() {
            Some(last) => self.range(last)?.end,
            None => start,
        };
        let closes = start <= end && end < range.end && self.md[end..].starts_with(']');
        closes.then_some(start..end)
    }
}

/// How many of `c` it starts with.
fn run(s: &str, c: char) -> usize {
    s.len() - s.trim_start_matches(c).len()
}

/// How many of `c` it ends with.
fn run_back(s: &str, c: char) -> usize {
    s.len() - s.trim_end_matches(c).len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each span of `md`: its source, and what's shown of it.
    fn found(md: &str) -> Vec<(&str, &str)> {
        spans(md)
            .into_iter()
            .map(|s| (&md[s.range], &md[s.inner]))
            .collect()
    }

    #[test]
    fn marks_and_whats_in_them() {
        assert_eq!(
            found("a **b** _c_ ~~d~~ ==e== `f` ``g`h`` $x$"),
            [
                ("**b**", "b"),
                ("_c_", "c"),
                ("~~d~~", "d"),
                ("==e==", "e"),
                ("`f`", "f"),
                ("``g`h``", "g`h"),
                ("$x$", "x")
            ]
        );
        assert_eq!(
            found("***both***"),
            [("***both***", "**both**"), ("**both**", "both")]
        );
    }

    #[test]
    fn marks_in_an_alerts_title() {
        assert_eq!(
            found("x\n\n> [!NOTE]- Very **hot** [é](u)\n> `a`\n\n> [!bug]+ *b*\n> c"),
            [
                ("**hot**", "hot"),
                ("[é](u)", "é"),
                ("`a`", "a"),
                ("*b*", "b")
            ]
        );
    }

    #[test]
    fn links_and_pictures() {
        let md = "[a **b**](<x y.md> \"t\") <https://e.com> https://f.com ![alt](p.png) [](e) ![](f.png)";
        assert_eq!(
            found(md),
            [
                ("[a **b**](<x y.md> \"t\")", "a **b**"),
                ("**b**", "b"),
                ("<https://e.com>", "https://e.com"),
                ("https://f.com", "https://f.com"),
                ("![alt](p.png)", "alt"),
                ("[](e)", ""),
                ("![](f.png)", "")
            ]
        );
        assert_eq!(
            spans(md)[0].kind,
            SpanKind::Link {
                url: "x y.md".into()
            }
        );
        assert_eq!(
            found("[a][r] [r]\n\n[r]: x"),
            [("[a][r]", "a"), ("[r]", "r")]
        );
        assert_eq!(
            found("[[Trip plan|the trip]] [[Trip]] ![[s.png|300]]"),
            [
                ("[[Trip plan|the trip]]", "the trip"),
                ("[[Trip]]", "Trip"),
                ("![[s.png|300]]", "300")
            ]
        );
    }

    #[test]
    fn footnotes_tags_and_escapes() {
        assert_eq!(
            found("[^n]: **z**\n\nA[^n] <kbd>K</kbd> \\*no\\*"),
            [
                ("**z**", "z"),
                ("[^n]", "n"),
                ("<kbd>", "<kbd>"),
                ("</kbd>", "</kbd>"),
                ("\\*", "*"),
                ("\\*", "*")
            ]
        );
    }

    #[test]
    fn wherever_they_are() {
        let md = "---\na: b\n---\n# Té **日本**\r\n\r\n> - [ ] é *x\n>   y* z\n\n| a | b |\n|---|---|\n| é | **c** |\n\n1. q\n\n   `w`\n";
        assert_eq!(
            found(md),
            [
                ("**日本**", "日本"),
                ("*x\n>   y*", "x\n>   y"),
                ("**c**", "c"),
                ("`w`", "w")
            ]
        );
        assert_eq!(found("```\n**no**\n```\n\n    `no`\n"), []);
        assert_eq!(found(""), []);
    }

    /// `MDPLUS_CORPUS=<folder> cargo test corpus -- --ignored --nocapture`:
    /// how many marks in real files are placed, and that all of them nest.
    #[test]
    #[ignore = "needs a folder of Markdown"]
    fn corpus() {
        let Ok(dir) = std::env::var("MDPLUS_CORPUS") else {
            return;
        };
        let mut dirs = vec![std::path::PathBuf::from(dir)];
        let (mut files, mut placed, mut marks) = (0, 0, 0);
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|x| x != "md") {
                    continue;
                }
                let Ok(md) = std::fs::read_to_string(&path) else {
                    continue;
                };
                files += 1;
                let all = spans(&md);
                let mut open: Vec<usize> = Vec::new();
                for s in &all {
                    assert!(s.range.start <= s.inner.start && s.inner.end <= s.range.end);
                    while open.last().is_some_and(|end| *end <= s.range.start) {
                        open.pop();
                    }
                    if let Some(end) = open.last() {
                        assert!(s.range.end <= *end, "{}: {s:?}", path.display());
                    }
                    open.push(s.range.end);
                }
                placed += all.len();
                let mut options = crate::options();
                options.render.escaped_char_spans = true;
                let arena = Arena::new();
                let lost_before = marks - (placed - all.len());
                marks += parse_document(&arena, &md, &options)
                    .descendants()
                    .filter(|n| {
                        matches!(
                            n.data().value,
                            NodeValue::Strong(_)
                                | NodeValue::Emph(_)
                                | NodeValue::Strikethrough(_)
                                | NodeValue::Highlight
                                | NodeValue::Code(_)
                                | NodeValue::Math(_)
                                | NodeValue::Link(_)
                                | NodeValue::WikiLink(_)
                                | NodeValue::Image(_)
                                | NodeValue::FootnoteReference(_)
                                | NodeValue::HtmlInline(_)
                                | NodeValue::Escaped
                        )
                    })
                    .count();
                let lost = marks - placed - lost_before;
                if lost > 0 {
                    println!("{lost} not placed: {}", path.display());
                }
            }
        }
        println!("{files} files, {placed} of {marks} marks placed");
    }
}
