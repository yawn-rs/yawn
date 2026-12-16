use std::borrow::Cow;

pub struct Block {
    pub open: usize,
    pub close: usize,
    pub names: Vec<String>,
}

fn is_id_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_id(c: u8) -> bool {
    is_id_start(c) || c.is_ascii_digit()
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_str(b: &[u8], mut i: usize, quote: u8) -> usize {
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

fn skip_raw(b: &[u8], mut i: usize) -> usize {
    let mut hashes = 0;
    while b.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if b.get(i) != Some(&b'"') {
        return i;
    }
    i += 1;
    while i < b.len() {
        if b[i] == b'"' {
            let mut n = 0;
            while n < hashes && b.get(i + 1 + n) == Some(&b'#') {
                n += 1;
            }
            if n == hashes {
                return i + 1 + n;
            }
        }
        i += 1;
    }
    b.len()
}

fn skip_block_comment(b: &[u8], mut i: usize) -> usize {
    let mut depth = 1;
    while i < b.len() && depth > 0 {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i.min(b.len())
}

fn skip_char(b: &[u8], i: usize) -> usize {
    if b.get(i + 1) == Some(&b'\\') {
        let mut j = i + 2;
        while j < b.len() && b[j] != b'\'' {
            j += 1;
        }
        return (j + 1).min(b.len());
    }
    let mut j = i + 1;
    if j < b.len() {
        j += src_char_len(b[j]);
    }
    if b.get(j) == Some(&b'\'') {
        return j + 1;
    }
    while j < b.len() && is_id(b[j]) {
        j += 1;
    }
    j
}

fn src_char_len(first: u8) -> usize {
    match first {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// The unmatched `}` that ends JavaScript starting at `from`, or the end of the text
pub fn end(b: &[u8], from: usize) -> usize {
    yawn_rsx::scan::js_end(b, from)
}

fn preceded_by_dot(b: &[u8], at: usize) -> bool {
    let mut i = at;
    while i > 0 && b[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i > 0 && b[i - 1] == b'.'
}

fn captures(b: &[u8], open: usize, close: usize) -> Vec<String> {
    let text = String::from_utf8_lossy(&b[open + 1..close]);
    text.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.bytes().all(is_id) && !n.as_bytes()[0].is_ascii_digit())
        .map(str::to_string)
        .collect()
}

/// After `js`: optional `( captures )`, then the `{` that opens the block
fn header(b: &[u8], after_js: usize) -> Option<(usize, Vec<String>)> {
    let mut i = skip_ws(b, after_js);
    let mut names = Vec::new();
    if b.get(i) == Some(&b'(') {
        let open = i;
        let mut depth = 0;
        while i < b.len() {
            match b[i] {
                b'"' => {
                    i = skip_str(b, i + 1, b'"');
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        names = captures(b, open, i);
        i = skip_ws(b, i + 1);
    }
    (b.get(i) == Some(&b'{')).then_some((i, names))
}

pub fn blocks(src: &str) -> Vec<Block> {
    let mut out = Vec::new();
    if !src.contains("js") {
        return out;
    }
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_str(b, i + 1, b'"'),
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => i = skip_block_comment(b, i + 2),
            b'\'' => i = skip_char(b, i),
            c if is_id_start(c) => {
                let start = i;
                while i < b.len() && is_id(b[i]) {
                    i += 1;
                }
                let word = &b[start..i];
                if matches!(word, b"r" | b"br") && matches!(b.get(i), Some(b'#' | b'"')) {
                    i = skip_raw(b, i);
                } else if word == b"js"
                    && !preceded_by_dot(b, start)
                    && let Some((open, names)) = header(b, i)
                {
                    let close = end(b, open + 1);
                    out.push(Block { open, close, names });
                    i = (close + 1).min(b.len());
                }
            }
            _ => i += 1,
        }
    }
    out
}

pub fn block_at(blocks: &[Block], offset: usize) -> Option<&Block> {
    blocks.iter().find(|bl| bl.open < offset && offset <= bl.close)
}

fn render(src: &str, keep: impl Fn(usize) -> bool) -> String {
    let mut out = String::with_capacity(src.len());
    for (i, c) in src.char_indices() {
        if keep(i) || c == '\n' || c == '\r' {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n(' ', c.len_utf16()));
        }
    }
    out
}

/// The text with every `js { }` body blanked out, so Rust, markup and CSS scanners never see
/// JavaScript. Positions stay the same.
pub fn blank(src: &str) -> Cow<'_, str> {
    let blocks = blocks(src);
    if blocks.is_empty() {
        return Cow::Borrowed(src);
    }
    Cow::Owned(render(src, |i| !blocks.iter().any(|bl| bl.open < i && i < bl.close)))
}

/// Only the `js { }` bodies, everything else blanked out: a document for a JavaScript service
pub fn virtual_doc(src: &str, blocks: &[Block]) -> String {
    render(src, |i| blocks.iter().any(|bl| bl.open < i && i < bl.close))
}
