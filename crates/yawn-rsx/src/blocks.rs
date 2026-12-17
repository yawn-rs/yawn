//! The block that ends the body of a component, `<view>…</view>` (or `<>…</>`), and the
//! `<style>…</style>` that stands directly in it. The compiler and the language server read them
//! the same way.

use crate::scan::{self, Kind};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    View,
    Style,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub tag: Tag,
    /// The `<` that opens the block
    pub start: usize,
    /// The opening tag, `<style lang="scss">`
    pub open: Range<usize>,
    /// What lies between the tags; up to the end of the body when the closing tag is missing
    pub content: Range<usize>,
    /// After the closing tag; the end of the body when it is missing
    pub end: usize,
    pub closed: bool,
    /// `<>` in place of `<view>`
    pub short: bool,
    /// The attributes of the opening tag
    pub attrs: Vec<Attr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub name_span: Range<usize>,
    pub value: Option<String>,
    pub value_span: Option<Range<usize>>,
}

impl Block {
    pub fn closing(&self) -> &'static str {
        match (self.tag, self.short) {
            (Tag::View, true) => "</>",
            (Tag::View, false) => "</view>",
            (Tag::Style, _) => "</style>",
        }
    }

    pub fn attr(&self, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.name == name)
    }
}

/// The blocks of the component body `src[from..to]` that stand at the start of a statement, in
/// order. A block that is not closed runs to the end of the body.
pub fn find(src: &str, from: usize, to: usize) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut i = from;
    let mut depth = 0usize;
    let mut boundary = true;
    while i < to {
        let Ok((kind, end)) = scan::token(&src[..to], i) else { break };
        match kind {
            Kind::Space | Kind::Comment => {}
            Kind::Open(_) => {
                depth += 1;
                boundary = false;
            }
            Kind::Close(_) => {
                depth = depth.saturating_sub(1);
                boundary = depth == 0 && &src[i..end] == "}";
            }
            Kind::Punct if depth == 0 && boundary && &src[i..end] == "<" => {
                if let Some(block) = open_at(src, i, to) {
                    i = block.end;
                    out.push(block);
                    boundary = true;
                    continue;
                }
                boundary = false;
            }
            Kind::Punct => boundary = depth == 0 && &src[i..end] == ";",
            _ => boundary = false,
        }
        i = end;
    }
    out
}

/// The `}` that closes the body of a component whose `{` is at `open`. The text of a `<style>`
/// is CSS and is not read as Rust, so its quotes, `//` and braces do not matter.
pub fn body_close(src: &str, open: usize, limit: usize) -> Result<usize, crate::Diagnostic> {
    let mut i = open + 1;
    let mut depth = 0usize;
    let mut boundary = true;
    while i < limit {
        let (kind, end) = scan::token(&src[..limit], i)?;
        match kind {
            Kind::Space | Kind::Comment => {}
            Kind::Open(_) => {
                depth += 1;
                boundary = false;
            }
            Kind::Close(c) => {
                if depth == 0 {
                    return if c == b'}' { Ok(i) } else { scan::find_close(src, open, limit) };
                }
                depth -= 1;
                boundary = depth == 0 && c == b'}';
            }
            Kind::Punct if depth == 0 && boundary && &src[i..end] == "<" => {
                if let Some(block) = open_at(src, i, limit)
                    && block.closed
                {
                    i = block.end;
                    boundary = true;
                    continue;
                }
                boundary = false;
            }
            Kind::Punct => boundary = depth == 0 && &src[i..end] == ";",
            _ => boundary = false,
        }
        i = end;
    }
    scan::find_close(src, open, limit)
}

/// The `<style>` blocks that stand in the content of `view` outside of any `{ }`, in order. The
/// text of a style is raw, so what it holds does not end the search early.
pub fn styles(src: &str, view: &Block) -> Vec<Block> {
    let to = view.content.end;
    let mut out = Vec::new();
    let mut i = view.content.start;
    let mut depth = 0usize;
    while i < to {
        let Ok((kind, end)) = scan::token(&src[..to], i) else { break };
        match kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Punct if depth == 0 && &src[i..end] == "<" => {
                if let Some(block) = open_at(src, i, to)
                    && block.tag == Tag::Style
                {
                    i = block.end;
                    out.push(block);
                    continue;
                }
            }
            _ => {}
        }
        i = end;
    }
    out
}

pub fn open_at(src: &str, start: usize, to: usize) -> Option<Block> {
    let after = start + 1;
    let (tag, short, name_end) = if src[after..to].starts_with('>') {
        (Tag::View, true, after)
    } else {
        let len = src[after..to]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(to - after);
        match &src[after..after + len] {
            "view" => (Tag::View, false, after + len),
            "style" => (Tag::Style, false, after + len),
            _ => return None,
        }
    };
    let (attrs, tag_end) = attrs(src, name_end, to)?;
    let block = Block {
        tag,
        start,
        open: start..tag_end,
        content: tag_end..to,
        end: to,
        closed: false,
        short,
        attrs,
    };
    let closing = block.closing();
    Some(match src[tag_end..to].find(closing) {
        Some(n) => Block {
            content: tag_end..tag_end + n,
            end: tag_end + n + closing.len(),
            closed: true,
            ..block
        },
        None => block,
    })
}

fn attrs(src: &str, mut i: usize, to: usize) -> Option<(Vec<Attr>, usize)> {
    let mut out = Vec::new();
    loop {
        i = scan::skip_trivia(src, i, to).ok()?;
        let rest = &src[i..to];
        if rest.starts_with('>') {
            return Some((out, i + 1));
        }
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ':'))
            .unwrap_or(rest.len());
        if len == 0 {
            return None;
        }
        let name = rest[..len].to_string();
        let name_span = i..i + len;
        i += len;
        let after = scan::skip_trivia(src, i, to).ok()?;
        if !src[after..to].starts_with('=') {
            out.push(Attr { name, name_span, value: None, value_span: None });
            continue;
        }
        let v = scan::skip_trivia(src, after + 1, to).ok()?;
        if !src[v..to].starts_with('"') {
            return None;
        }
        let close = src[v + 1..to].find('"')? + v + 1;
        out.push(Attr {
            name,
            name_span,
            value: Some(src[v + 1..close].to_string()),
            value_span: Some(v + 1..close),
        });
        i = close + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(body: &str) -> Vec<Block> {
        find(body, 0, body.len())
    }

    #[test]
    fn finds_the_view_after_the_setup_code_and_the_style_in_it() {
        let body = "let a = 1; if a < 2 { x(); }\n<view><p>\"x\"</p>\n<style lang=\"scss\">p { a { color: red } }</style></view>";
        let blocks = all(body);
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].tag, blocks[0].short, blocks[0].closed), (Tag::View, false, true));
        let styles = styles(body, &blocks[0]);
        assert_eq!(styles.len(), 1);
        assert_eq!(styles[0].attr("lang").and_then(|a| a.value.as_deref()), Some("scss"));
        assert_eq!(&body[styles[0].content.clone()], "p { a { color: red } }");
        assert_eq!(styles[0].end, blocks[0].content.end);
    }

    #[test]
    fn the_short_form_is_a_view() {
        let body = "let n = 1;\n<><b /></>";
        let blocks = all(body);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].short && blocks[0].tag == Tag::View);
        assert_eq!(&body[blocks[0].content.clone()], "<b />");
    }

    #[test]
    fn a_comparison_is_not_a_block() {
        assert!(all("let a = x < view; let b = y < style;").is_empty());
        assert!(all("let v = Vec::<u8>::new();").is_empty());
        assert!(all("foo(<view>);").is_empty());
    }

    #[test]
    fn a_block_that_is_not_closed_runs_to_the_end() {
        let body = "<view><p>\"x\"</p>";
        let blocks = all(body);
        assert!(!blocks[0].closed);
        assert_eq!(blocks[0].content, 6..body.len());
    }

    #[test]
    fn the_body_ends_after_a_view_with_a_style_of_quotes_and_slashes() {
        let src =
            "{ <view><p /><style>a::after { content: \"'\"; b: url(//x/y); }</style></view> } rest";
        let close = body_close(src, 0, src.len()).unwrap();
        assert_eq!(&src[close..], "} rest");
        assert!(body_close("{ <view></view> ", 0, 16).is_err());
    }

    #[test]
    fn the_style_is_raw_text() {
        let body =
            "<view><p /><style>.a::after { content: \"'\"; } .b { margin: 0 }</style><b /></view>";
        let view = &all(body)[0];
        let styles = styles(body, view);
        assert_eq!(styles.len(), 1);
        assert!(styles[0].closed);
    }

    #[test]
    fn a_style_in_braces_is_not_found() {
        let body = "<view>{ a <style> b }</view>";
        assert!(styles(body, &all(body)[0]).is_empty());
    }
}
