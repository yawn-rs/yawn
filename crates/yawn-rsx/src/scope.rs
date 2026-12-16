//! CSS of a component's `style { }` block, limited to the elements of that component: every selector
//! gets the attribute the generated code puts on the elements of the component's `view`, and
//! `:global(...)` leaves a selector alone.

const GROUPS: &[&str] = &["media", "supports", "layer", "container", "scope", "document"];

/// The attribute that marks the elements of a component: `data-y-` and 8 hex digits made from the
/// path of its file and its name
pub fn attribute(path: &str, component: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.bytes().chain(std::iter::once(0)).chain(component.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("data-y-{:08x}", (h ^ (h >> 32)) as u32)
}

/// `css` with the selectors of its rules limited to the elements marked with `attr`
pub fn scope(css: &str, attr: &str) -> String {
    let mut out = String::with_capacity(css.len() + css.len() / 4);
    rules(css, attr, false, &mut out);
    out
}

fn skip_string(b: &[u8], mut i: usize) -> usize {
    let quote = b[i];
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

fn skip_comment(b: &[u8], i: usize) -> usize {
    let mut j = i + 2;
    while j + 1 < b.len() {
        if b[j] == b'*' && b[j + 1] == b'/' {
            return j + 2;
        }
        j += 1;
    }
    b.len()
}

/// The end of what comes before the next `{`, `;` or `}` outside brackets, strings and comments
fn prelude(css: &str, start: usize) -> usize {
    let b = css.as_bytes();
    let (mut i, mut depth) = (start, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                i = skip_string(b, i);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = skip_comment(b, i);
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' | b';' | b'}' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// The `}` that closes the `{` at `open`
fn block_end(css: &str, open: usize) -> usize {
    let b = css.as_bytes();
    let (mut i, mut depth) = (open, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                i = skip_string(b, i);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = skip_comment(b, i);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

fn at_name(head: &str) -> String {
    head.trim_start_matches('@')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Splits off the white space and comments a rule starts with
fn split_lead(head: &str) -> (&str, &str) {
    let b = head.as_bytes();
    let mut i = 0;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if b.get(i) == Some(&b'/') && b.get(i + 1) == Some(&b'*') {
            i = skip_comment(b, i);
        } else {
            return head.split_at(i);
        }
    }
}

fn rules(css: &str, attr: &str, in_rule: bool, out: &mut String) {
    let mut i = 0;
    while i < css.len() {
        let end = prelude(css, i);
        if end >= css.len() {
            out.push_str(&css[i..]);
            return;
        }
        match css.as_bytes()[end] {
            b'{' => {
                let close = block_end(css, end);
                let head = &css[i..end];
                let body = &css[end + 1..close.min(css.len())];
                let (lead, rest) = split_lead(head);
                if rest.starts_with('@') {
                    out.push_str(head);
                    out.push('{');
                    if GROUPS.contains(&at_name(rest).as_str()) {
                        rules(body, attr, in_rule, out);
                    } else {
                        out.push_str(body);
                    }
                } else {
                    out.push_str(lead);
                    out.push_str(&selectors(rest, attr, !in_rule));
                    out.push('{');
                    rules(body, attr, true, out);
                }
                if close < css.len() {
                    out.push('}');
                }
                i = close + 1;
            }
            _ => {
                out.push_str(&css[i..=end]);
                i = end + 1;
            }
        }
    }
}

fn split_top(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut parts, mut start, mut i, mut depth) = (Vec::new(), 0, 0, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                i = skip_string(b, i);
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start.min(s.len())..]);
    parts
}

fn selectors(head: &str, attr: &str, add_scope: bool) -> String {
    let parts = split_top(head, b',');
    let mut out = String::with_capacity(head.len() + 32);
    for (k, part) in parts.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        out.push_str(&complex(part, attr, add_scope));
    }
    out
}

fn is_combinator(c: u8) -> bool {
    c.is_ascii_whitespace() || matches!(c, b'>' | b'+' | b'~')
}

fn complex(sel: &str, attr: &str, add_scope: bool) -> String {
    let b = sel.as_bytes();
    let mut out = String::with_capacity(sel.len() + 32);
    let mut i = 0;
    while i < b.len() {
        if is_combinator(b[i]) {
            let s = i;
            while i < b.len() && is_combinator(b[i]) {
                i += 1;
            }
            out.push_str(&sel[s..i]);
            continue;
        }
        let s = i;
        let mut depth = 0usize;
        while i < b.len() {
            match b[i] {
                b'\\' => {
                    i += 2;
                    continue;
                }
                b'"' | b'\'' => {
                    i = skip_string(b, i);
                    continue;
                }
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                c if depth == 0 && is_combinator(c) => break,
                _ => {}
            }
            i += 1;
        }
        out.push_str(&compound(&sel[s..i.min(sel.len())], attr, add_scope));
    }
    out
}

/// The `)` that closes the `(` at `open`
fn matching_paren(b: &[u8], open: usize) -> usize {
    let (mut i, mut depth) = (open, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                i = skip_string(b, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Puts the attribute in a compound selector before its first pseudo-class or pseudo-element
fn with_attr(local: &str, attr: &str) -> String {
    let b = local.as_bytes();
    let (mut i, mut depth) = (0, 0usize);
    let mut at = local.len();
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                i = skip_string(b, i);
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => {
                at = i;
                break;
            }
            _ => {}
        }
        i += 1;
    }
    format!("{}[{attr}]{}", &local[..at], &local[at..])
}

fn compound(c: &str, attr: &str, add_scope: bool) -> String {
    let b = c.as_bytes();
    let mut pieces: Vec<(String, bool)> = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i..].starts_with(":global(") {
            let open = i + ":global".len();
            let close = matching_paren(b, open).min(c.len());
            if !cur.is_empty() {
                pieces.push((std::mem::take(&mut cur), false));
            }
            pieces.push((c[open + 1..close].to_string(), true));
            i = (close + 1).min(c.len());
            continue;
        }
        let step = match b[i] {
            b'\\' => {
                let next = c[i + 1..].chars().next().map_or(0, char::len_utf8);
                1 + next
            }
            _ => c[i..].chars().next().map_or(1, char::len_utf8),
        };
        cur.push_str(&c[i..i + step]);
        i += step;
    }
    if !cur.is_empty() {
        pieces.push((cur, false));
    }
    let first_local = pieces.iter().position(|(_, global)| !global);
    if let (true, Some(k)) = (add_scope, first_local)
        && !pieces[k].0.starts_with('&')
    {
        pieces[k].0 = with_attr(&pieces[k].0, attr);
    }
    pieces.into_iter().map(|(text, _)| text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "data-y-1";

    fn s(css: &str) -> String {
        scope(css, A)
    }

    #[test]
    fn selectors_get_the_attribute() {
        assert_eq!(s(".card { padding: 1rem; }"), ".card[data-y-1] { padding: 1rem; }");
        assert_eq!(s("h2{margin:0}"), "h2[data-y-1]{margin:0}");
        assert_eq!(
            s("main { a: b; }\nbutton { c: d; }"),
            "main[data-y-1] { a: b; }\nbutton[data-y-1] { c: d; }"
        );
    }

    #[test]
    fn every_compound_gets_it_and_a_list_is_split() {
        assert_eq!(
            s(".a .b > c, d + e { x: y }"),
            ".a[data-y-1] .b[data-y-1] > c[data-y-1], d[data-y-1] + e[data-y-1] { x: y }"
        );
        assert_eq!(s(":is(.a, .b) c { x: y }"), "[data-y-1]:is(.a, .b) c[data-y-1] { x: y }");
    }

    #[test]
    fn the_attribute_goes_before_pseudo_classes_and_elements() {
        assert_eq!(s("a:hover { x: y }"), "a[data-y-1]:hover { x: y }");
        assert_eq!(s("p::before { x: y }"), "p[data-y-1]::before { x: y }");
        assert_eq!(s("li:nth-child(2n+1) { x: y }"), "li[data-y-1]:nth-child(2n+1) { x: y }");
        assert_eq!(
            s("input[type=\"a:b\"]:focus { x: y }"),
            "input[type=\"a:b\"][data-y-1]:focus { x: y }"
        );
    }

    #[test]
    fn global_leaves_a_compound_alone() {
        assert_eq!(s(".card :global(.tag) { x: y }"), ".card[data-y-1] .tag { x: y }");
        assert_eq!(s(":global(body) { margin: 0 }"), "body { margin: 0 }");
        assert_eq!(s(".a:global(.b) { x: y }"), ".a[data-y-1].b { x: y }");
        assert_eq!(s(":global(.a) :global(.b) { x: y }"), ".a .b { x: y }");
        assert_eq!(s(":global(.a:not(.b)) { x: y }"), ".a:not(.b) { x: y }");
    }

    #[test]
    fn escapes_and_strings_are_not_mistaken_for_syntax() {
        assert_eq!(s(".md\\:flex { x: y }"), ".md\\:flex[data-y-1] { x: y }");
        assert_eq!(
            s(".a::after { content: \"}\"; x: y }"),
            ".a[data-y-1]::after { content: \"}\"; x: y }"
        );
        assert_eq!(
            s(".a { background: url(data:image/png;base64,AAA) }"),
            ".a[data-y-1] { background: url(data:image/png;base64,AAA) }"
        );
    }

    #[test]
    fn group_at_rules_are_followed_and_others_are_kept() {
        assert_eq!(
            s("@media (min-width: 1px) { .a { x: y } }"),
            "@media (min-width: 1px) { .a[data-y-1] { x: y } }"
        );
        assert_eq!(
            s("@supports (display: grid) { @media print { .a { x: y } } }"),
            "@supports (display: grid) { @media print { .a[data-y-1] { x: y } } }"
        );
        let kept = "@keyframes spin { from { a: b } to { c: d } }";
        assert_eq!(s(kept), kept);
        let font = "@font-face { font-family: X; src: url(x.woff2); }";
        assert_eq!(s(font), font);
        assert_eq!(
            s("@import url(a.css); .a { x: y }"),
            "@import url(a.css); .a[data-y-1] { x: y }"
        );
    }

    #[test]
    fn nested_rules_follow_their_parent() {
        assert_eq!(
            s(".a { color: red; .b { x: y } &:hover { z: w } :global(.c) { q: r } }"),
            ".a[data-y-1] { color: red; .b { x: y } &:hover { z: w } .c { q: r } }"
        );
        assert_eq!(
            s(".a { @media (x) { color: red; } }"),
            ".a[data-y-1] { @media (x) { color: red; } }"
        );
    }

    #[test]
    fn comments_and_empty_input_pass_through() {
        assert_eq!(s(""), "");
        assert_eq!(s("/* x */ .a { b: c }"), "/* x */ .a[data-y-1] { b: c }");
        assert_eq!(s(".a { b: c }\n/* end */"), ".a[data-y-1] { b: c }\n/* end */");
        assert_eq!(s(".a { b: c"), ".a[data-y-1] { b: c");
    }

    #[test]
    fn the_attribute_depends_on_file_and_component() {
        let a = attribute("src/a.rsx", "Card");
        assert!(a.starts_with("data-y-") && a.len() == "data-y-".len() + 8);
        assert_eq!(a, attribute("src/a.rsx", "Card"));
        assert_ne!(a, attribute("src/b.rsx", "Card"));
        assert_ne!(a, attribute("src/a.rsx", "Other"));
    }
}
