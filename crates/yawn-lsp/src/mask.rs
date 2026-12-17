use yawn_rsx::scan::{self, Kind};

const MASK: u8 = 0;
const KEEP: u8 = 1;
const QUOTE: u8 = 2;

#[derive(Default)]
struct Blocks {
    views: Vec<(usize, usize)>,
    styles: Vec<(usize, usize, String)>,
}

fn blocks(src: &str) -> Blocks {
    let mut out = Blocks::default();
    let mut i = 0;
    let mut depth = 0usize;
    while i < src.len() {
        let Ok((kind, end)) = scan::token(src, i) else {
            break;
        };
        match kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident if depth == 0 && &src[i..end] == "component" => {
                let (mut j, mut paren, mut open) = (end, 0i32, None);
                while j < src.len() {
                    let Ok((k, e)) = scan::token(src, j) else {
                        break;
                    };
                    match k {
                        Kind::Open(b'(') => paren += 1,
                        Kind::Close(b')') => paren -= 1,
                        Kind::Open(b'{') if paren == 0 => {
                            open = Some(j);
                            break;
                        }
                        _ => {}
                    }
                    j = e;
                }
                let Some(open) = open else { break };
                let close = yawn_rsx::blocks::body_close(src, open, src.len()).unwrap_or(src.len());
                inside_component(src, open + 1, close, &mut out);
                i = (close + 1).min(src.len());
                depth = 0;
                continue;
            }
            _ => {}
        }
        i = end;
    }
    out
}

fn inside_component(src: &str, from: usize, to: usize, out: &mut Blocks) {
    for block in yawn_rsx::blocks::find(src, from, to) {
        if block.tag != yawn_rsx::blocks::Tag::View {
            continue;
        }
        let mut at = block.content.start;
        for style in yawn_rsx::blocks::styles(src, &block) {
            out.views.push((at, style.start));
            let lang = style.attr("lang").and_then(|a| a.value.as_deref()).unwrap_or("css");
            out.styles.push((style.content.start, style.content.end, lang.to_string()));
            at = style.end;
        }
        out.views.push((at, block.content.end));
    }
}

/// The markup of the views, as HTML
pub fn html(src: &str) -> String {
    let src = &*crate::js::blank(src);
    let mut state = vec![MASK; src.len()];
    for (from, to) in blocks(src).views {
        view(src, from, to, &mut state);
    }
    render(src, &state, &[])
}

/// The `<style>` blocks that are CSS or SCSS, as one text, for the diagnostics. The indented
/// syntax is checked by the compiler, so its blocks are left out.
pub fn css(src: &str) -> String {
    let src = &*crate::js::blank(src);
    let mut state = vec![MASK; src.len()];
    for (from, to, lang) in blocks(src).styles {
        if lang != "sass" {
            state[from..to].fill(KEEP);
        }
    }
    render(src, &state, &[])
}

/// `"scss"` when a `<style>` block of the file is SCSS (the service for it reads CSS as well),
/// `"css"` otherwise
pub fn css_lang(src: &str) -> &'static str {
    let src = &*crate::js::blank(src);
    if blocks(src).styles.iter().any(|(_, _, lang)| lang == "scss") { "scss" } else { "css" }
}

/// Every `<style>` block as one text for completion and hover. A block of the indented syntax is
/// turned into SCSS by adding `{`, `;` and `}` at the ends of its lines, so that every other
/// character keeps its line and column.
pub fn css_service(src: &str) -> String {
    let src = &*crate::js::blank(src);
    let mut state = vec![MASK; src.len()];
    let mut extra: Vec<(usize, String)> = Vec::new();
    for (from, to, lang) in blocks(src).styles {
        state[from..to].fill(KEEP);
        if lang == "sass" {
            extra.extend(sass_to_scss(&src[from..to]).into_iter().map(|(at, t)| (from + at, t)));
        }
    }
    render(src, &state, &extra)
}

/// The service to ask about [`css_service`]: SCSS when any block is SCSS or Sass
pub fn css_service_lang(src: &str) -> &'static str {
    let src = &*crate::js::blank(src);
    if blocks(src).styles.iter().any(|(_, _, lang)| lang != "css") { "scss" } else { "css" }
}

/// Whether `offset` is in a `<style lang="sass">` block
pub fn in_sass(src: &str, offset: usize) -> bool {
    let src = &*crate::js::blank(src);
    blocks(src)
        .styles
        .iter()
        .any(|(from, to, lang)| lang == "sass" && (*from..=*to).contains(&offset))
}

/// What to add to the lines of a block of the indented syntax to make it SCSS: the offsets of the
/// ends of lines and the text for each, in order
fn sass_to_scss(text: &str) -> Vec<(usize, String)> {
    struct Line {
        end: usize,
        indent: usize,
        code: bool,
        ends_with: Option<char>,
    }
    let mut lines = Vec::new();
    let mut at = 0;
    for raw in text.split('\n') {
        let end = at + raw.trim_end_matches('\r').len();
        let body = raw.trim_end_matches('\r');
        let trimmed = body.trim();
        lines.push(Line {
            end,
            indent: body.len() - body.trim_start().len(),
            code: !trimmed.is_empty()
                && !trimmed.starts_with("//")
                && !trimmed.starts_with("/*")
                && !trimmed.starts_with('*'),
            ends_with: trimmed.chars().last(),
        });
        at += raw.len() + 1;
    }
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut add = |at: usize, t: &str| match out.last_mut() {
        Some((last, s)) if *last == at => s.push_str(t),
        _ => out.push((at, t.to_string())),
    };
    let mut open: Vec<usize> = Vec::new();
    let code: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].code).collect();
    for (n, &i) in code.iter().enumerate() {
        let indent = lines[i].indent;
        let mut closers = 0;
        while open.last().is_some_and(|&o| o >= indent) {
            open.pop();
            closers += 1;
        }
        if closers > 0 && i > 0 {
            add(lines[i - 1].end, &"}".repeat(closers));
        }
        let next = code.get(n + 1).map(|&j| lines[j].indent);
        match lines[i].ends_with {
            Some(',' | '{' | ';' | '}') | None => {}
            _ if next.is_some_and(|m| m > indent) => {
                open.push(indent);
                add(lines[i].end, " {");
            }
            _ => add(lines[i].end, ";"),
        }
    }
    if !open.is_empty() {
        add(text.len(), &"}".repeat(open.len()));
    }
    out
}

fn render(src: &str, state: &[u8], extra: &[(usize, String)]) -> String {
    let mut out = String::with_capacity(src.len());
    let mut next = 0;
    for (i, c) in src.char_indices() {
        while let Some((at, t)) = extra.get(next).filter(|(at, _)| *at == i) {
            let _ = at;
            out.push_str(t);
            next += 1;
        }
        match state[i] {
            KEEP => out.push(c),
            QUOTE => out.push('"'),
            _ if c == '\n' || c == '\r' => out.push(c),
            _ => out.extend(std::iter::repeat_n(' ', c.len_utf16())),
        }
    }
    for (_, t) in &extra[next..] {
        out.push_str(t);
    }
    out
}

fn keep(state: &mut [u8], from: usize, to: usize) {
    let to = to.min(state.len());
    state[from..to].fill(KEEP);
}

fn view(src: &str, from: usize, to: usize, state: &mut [u8]) {
    let mut i = from;
    while i < to {
        let Ok((kind, end)) = scan::token(&src[..to], i) else {
            return;
        };
        match kind {
            Kind::Punct if &src[i..end] == "<" => {
                i = tag(src, i, end, to, state);
                continue;
            }
            Kind::Str => {
                let inner_end =
                    if end > i + 1 && src[..end].ends_with('"') { end - 1 } else { end };
                let b = src.as_bytes();
                let mut j = i + 1;
                while j < inner_end {
                    match b[j] {
                        b'\\' => j += 2,
                        b'{' => {
                            // `{{` is a literal brace, `{expr}` is Rust
                            if b.get(j + 1) == Some(&b'{') {
                                j += 2;
                            } else {
                                j = scan::find_close(src, j, inner_end)
                                    .map_or(inner_end, |c| c + 1);
                            }
                        }
                        _ => {
                            let n = src[j..].chars().next().map_or(1, char::len_utf8);
                            keep(state, j, j + n);
                            j += n;
                        }
                    }
                }
            }
            Kind::Open(b'{') => {
                i = scan::find_close(src, i, to).map_or(to, |c| c + 1);
                continue;
            }
            Kind::Ident if matches!(&src[i..end], "if" | "for") => {
                // head up to the block's `{`, which is blanked as well
                let mut j = end;
                let mut depth = 0i32;
                while j < to {
                    let Ok((k, e)) = scan::token(&src[..to], j) else {
                        return;
                    };
                    match k {
                        Kind::Open(b'{') if depth == 0 => {
                            j = e;
                            break;
                        }
                        Kind::Open(_) => depth += 1,
                        Kind::Close(_) => depth -= 1,
                        _ => {}
                    }
                    j = e;
                }
                i = j;
                continue;
            }
            Kind::Ident if &src[i..end] == "else" => {
                // `else {` ends in the block brace; `else if` continues with the `if` head
                let after = scan::skip_trivia(src, end, to).unwrap_or(end);
                i = if src[after..to].starts_with('{') { after + 1 } else { end };
                continue;
            }
            _ => {}
        }
        i = end;
    }
}

fn tag(src: &str, lt: usize, after_lt: usize, to: usize, state: &mut [u8]) -> usize {
    if src[after_lt..to].starts_with('/') {
        let close = src[after_lt..to].find('>').map_or(to, |n| after_lt + n + 1);
        keep(state, lt, close);
        return close;
    }
    keep(state, lt, after_lt);
    let mut i = after_lt;
    while i < to {
        let Ok((kind, end)) = scan::token(&src[..to], i) else {
            return to;
        };
        match kind {
            Kind::Open(b'{') => {
                // attribute value `{expr}` -> `""`
                let close = scan::find_close(src, i, to);
                state[i] = QUOTE;
                if let Ok(c) = close {
                    state[c] = QUOTE;
                    i = c + 1;
                    continue;
                }
                return to;
            }
            Kind::Punct if src[i..end].contains('>') => {
                keep(state, i, end);
                return end;
            }
            Kind::Js => {
                // `on:click=js { ... }` -> `on:click=""`
                state[i] = QUOTE;
                state[end - 1] = QUOTE;
            }
            _ => keep(state, i, end),
        }
        i = end;
    }
    to
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_keeps_markup_and_blanks_rust() {
        let src = "use a::b;\ncomponent C() {\n    let x = 1;\n    <view>\n        <p class={x} id=\"i\">\"hi {x}\"</p>\n        if x > 1 {\n            <b />\n        } else {\n            <i />\n        }\n    </view>\n}\n";
        let h = html(src);
        assert_eq!(h.len(), src.len());
        assert_eq!(h.lines().count(), src.lines().count());
        assert!(h.contains("<p class=\" \" id=\"i\"> hi     </p>"), "{h}");
        assert!(h.contains("<b />") && h.contains("<i />"));
        assert!(
            !h.contains("let") && !h.contains("use") && !h.contains("if") && !h.contains("else"),
            "{h}"
        );
    }

    #[test]
    fn css_keeps_only_style_blocks() {
        let src = "component C() {\n    <view>\n        <p />\n        <style>\n            p { color: red; }\n        </style>\n    </view>\n}\n";
        let c = css(src);
        assert!(c.contains("p { color: red; }") && !c.contains("view") && !c.contains("<p"));
        assert_eq!(c.len(), src.len());
    }

    #[test]
    fn html_leaves_out_the_style_of_the_view() {
        let src = "component C() { <view><p />\n<style>a::after { content: \"<q>\"; }</style><b /></view> }";
        let h = html(src);
        assert!(
            h.contains("<p") && h.contains("<b") && !h.contains("<q") && !h.contains("content")
        );
        assert_eq!(h.len(), src.len());
    }

    #[test]
    fn the_indented_syntax_gets_braces_and_semicolons_at_the_ends_of_lines() {
        let src = "component C() {\n    <view><p />\n        <style lang=\"sass\">\n            $gap: 1rem\n            .card\n                padding: $gap\n                &:hover\n                    color: red\n\n            .b\n                top: 0\n        </style>\n    </view>\n}\n";
        let c = css_service(src);
        let lines: Vec<&str> = c.lines().collect();
        let line = |n: usize| lines[n].trim_end();
        assert_eq!(line(3), "            $gap: 1rem;");
        assert_eq!(line(4), "            .card {");
        assert_eq!(line(5), "                padding: $gap;");
        assert_eq!(line(6), "                &:hover {");
        assert_eq!(line(7), "                    color: red;");
        assert_eq!(line(8), "}}");
        assert_eq!(line(9), "            .b {");
        assert_eq!(line(10), "                top: 0;");
        assert!(line(11).trim_start().starts_with('}'));
        assert_eq!(c.lines().count(), src.lines().count());
        assert!(in_sass(src, src.find("padding").unwrap()));
        assert!(!in_sass(src, src.find("<p").unwrap()));
        assert_eq!(css_service_lang(src), "scss");
        assert!(css(src).trim().is_empty());
    }

    #[test]
    fn unfinished_markup_does_not_panic() {
        for src in [
            "component C() { <view> <di",
            "component C() { <view><p class={",
            "component C() { <view>\"abc",
            "component C() { <view><style>a {",
        ] {
            let _ = (html(src), css(src));
        }
    }

    #[test]
    fn non_ascii_text_keeps_utf16_columns() {
        let src = "component C() { <view><b>\"−é\"</b></view> }";
        assert_eq!(
            html(src).chars().map(char::len_utf16).sum::<usize>(),
            src.chars().map(char::len_utf16).sum::<usize>()
        );
    }
}
