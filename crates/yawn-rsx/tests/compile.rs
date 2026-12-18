use yawn_rsx::{Diagnostic, compile};

fn ok(src: &str) -> String {
    match compile(src, "t.rsx") {
        Ok(c) => c.rust,
        Err(d) => panic!("{}", d.render("t.rsx", src)),
    }
}

fn err(src: &str) -> (Diagnostic, String) {
    match compile(src, "t.rsx") {
        Ok(c) => panic!("expected an error, got:\n{}", c.rust),
        Err(d) => {
            let text = d.render("t.rsx", src);
            (d, text)
        }
    }
}

fn pointed<'a>(src: &'a str, d: &Diagnostic) -> &'a str {
    &src[d.span.clone()]
}

#[test]
fn component_becomes_struct_and_impl() {
    let out =
        ok("component Hello(name: String, n: Sig<i32>) {\n    <view><p>\"hi\"</p></view>\n}\n");
    assert!(out.contains("pub struct Hello {"));
    assert!(out.contains("pub name: String,"));
    assert!(out.contains("pub n: Sig<i32>,"));
    assert!(out.contains("impl ::yawn::ui::Component for Hello"));
    assert!(out.contains("let Self { name, n } = self;"));
    assert!(out.contains("__rt::template(\"<p>hi</p>\")"), "{out}");
}

#[test]
fn component_without_props_derives_default() {
    let out = ok("component A() { <view><b /></view> }");
    assert!(out.contains("#[derive(Default)]\npub struct A {"));
}

#[test]
fn plain_rust_is_copied_unchanged() {
    let src = "use std::fmt;\n\nfn helper() -> u32 { 1 }\n\ncomponent A() { <view><b /></view> }\n\nfn after() {}\n";
    let out = ok(src);
    assert!(out.contains("use std::fmt;\n\nfn helper() -> u32 { 1 }\n"));
    assert!(out.contains("fn after() {}"));
}

#[test]
fn pub_component_is_accepted() {
    let out = ok("pub component A() { <view><b /></view> }");
    assert_eq!(out.matches("pub pub").count(), 0);
    assert!(out.contains("pub struct A"));
}

#[test]
fn static_and_dynamic_text() {
    let out = ok(
        "component A() { let n = signal(1); <view> <p>\"plain {{braces}}\"</p> <p>\"n = {n}, {n:>4}\"</p> </view> }",
    );
    assert!(out.contains("__rt::text_lit(\"plain {braces}\")"));
    assert!(out.contains("__rt::text_fmt(move || ::std::format!(\"n = {}, {:>4}\", (n), (n)))"));
}

#[test]
fn attributes_events_and_directives() {
    let out = ok(r#"component A() {
    let n = signal(0);
    <view>
        <button class="a b" disabled id="x-{n}" title={n.get().to_string()} class:on={n.get() > 0}
                prop:value={n.get()} on:click={move || n.set(1)} data-k="v">"x"</button>
    </view>
}"#);
    // the literal attributes and the text are the markup of one template; the root is the only place
    assert!(out.contains("__rt::template_holes(\"<button class=\\\"a b\\\" disabled=\\\"\\\" data-k=\\\"v\\\">x</button>\", &[&[]])"), "{out}");
    assert!(
        out.contains("__rt::bind_attr(__e2, \"id\", move || ::std::format!(\"x-{}\", (n)));"),
        "{out}"
    );
    assert!(out.contains("__rt::bind_attr(__e2, \"title\", move || (n.get().to_string()));"));
    assert!(out.contains("__rt::bind_class(__e2, \"on\", move || (n.get() > 0));"));
    assert!(out.contains("__rt::bind_prop(__e2, \"value\", move || (n.get()));"));
    assert!(out.contains("__rt::listen(__e2, \"click\", (move || n.set(1)));"));
}

#[test]
fn void_elements_need_no_closing_tag() {
    let out = ok("component A() { <view><input type=\"text\"> <br> <hr /></view> }");
    assert_eq!(out.matches("__rt::template(").count(), 3);
    assert!(out.contains("__rt::template(\"<input type=\\\"text\\\">\")"), "{out}");
    assert!(
        out.contains("__rt::template(\"<br>\")") && out.contains("__rt::template(\"<hr>\")"),
        "{out}"
    );
}

#[test]
fn a_subtree_of_literals_is_one_template() {
    let out = ok(
        "component A() { <view><div class=\"a b\" data-x=\"1 & 2\"><p>\"x < y\"</p><br><input disabled></div></view> }",
    );
    assert!(out.contains("__rt::template(\"<div class=\\\"a b\\\" data-x=\\\"1 &amp; 2\\\"><p>x &lt; y</p><br><input disabled=\\\"\\\"></div>\")"), "{out}");
    assert_eq!(out.matches("__rt::element(").count(), 0);
}

#[test]
fn the_static_parts_around_dynamic_ones_are_templates_of_their_own() {
    let out = ok(
        "component A(n: Sig<i32>) { <view><div class=\"row\"><span class=\"c\"><b>\"fixed\"</b></span><i>{n.get()}</i></div></view> }",
    );
    // one template for the whole element: the `<i>` that takes the dynamic text is a place in it
    assert!(out.contains("__rt::template_holes(\"<div class=\\\"row\\\"><span class=\\\"c\\\"><b>fixed</b></span><i></i></div>\", &[&[], &[1u8]])"), "{out}");
    assert_eq!(out.matches("__rt::element(").count(), 0, "{out}");
}

#[test]
fn what_the_html_parser_would_rewrite_stays_node_by_node() {
    // (source, markup that must not be written into any template). The outer element is built
    // node by node; its children may still be templates, which is fine: they're separate trees.
    for (src, forbidden) in [
        ("<table><tr><td>\"x\"</td></tr></table>", "<table"),
        ("<p><div>\"x\"</div></p>", "<p><div>"),
        ("<a href=\"#\"><a href=\"#\">\"x\"</a></a>", "<a href=\\\"#\\\"><a"),
        ("<button><button>\"x\"</button></button>", "<button><button>"),
        ("<ul><li><li>\"x\"</li></li></ul>", "<li><li>"),
        ("<textarea>\"x\"</textarea>", "<textarea"),
        ("<img src=\"/assets/logo.png\">", "<img"),
        ("<span>\"\"</span>", "<span></span>"),
        ("<span class=\"a\\nb\"></span>", "<span class"),
        ("<svg><div>\"x\"</div></svg>", "<svg><div>"),
    ] {
        let out = ok(&format!("component A() {{ <view>{src}</view> }}"));
        assert!(!out.contains(forbidden), "{src}: `{forbidden}` must not be markup:\n{out}");
    }
}

#[test]
fn components_get_props_and_children() {
    let out = ok(
        "component A() { <view><Card title=\"t\" n={1 + 2} flag><p>\"x\"</p></Card> <Other /></view> }",
    );
    assert!(out.contains("::yawn::ui::Component::render(Card {"));
    assert!(out.contains("title: ::core::convert::Into::into(\"t\"),"));
    assert!(out.contains("n: (1 + 2),"));
    assert!(out.contains("flag: true,"));
    assert!(out.contains("children: ::yawn::ui::Children::new(move || {"));
    assert!(out.contains("Component::render(Other {"));
}

#[test]
fn loop_variables_are_cloned_per_closure() {
    let out = ok(
        "component A() { let l = signal(vec![1]); <view> for x in l.get() key *x { <button on:click={move || drop(x)}>\"{x}\"</button> } </view> }",
    );
    // Every closure that uses `x` gets its own copy, so none of them moves it away from the others.
    assert_eq!(out.matches("let x = ::core::clone::Clone::clone(&x);").count(), 2, "{out}");
    assert!(out.contains("__rt::listen(__e3, \"click\", (move || drop(x)))"), "{out}");
}

#[test]
fn setup_locals_are_auto_cloned_for_props_and_reactive_closures() {
    let out = ok(
        r#"component A() {
            let title = String::from("hi");
            let count = signal(0);
            <view>
                if count.get() > 0 {
                    <Card title={title} n={count.get()} />
                }
                <Footer title={title} />
            </view>
        }"#,
    );
    assert!(out.contains("let title = ::core::clone::Clone::clone(&title);"), "{out}");
    assert!(out.contains("title: ::core::clone::Clone::clone(&(title)),"), "{out}");
}

#[test]
fn unicode_escapes_in_strings_are_not_interpolations() {
    let out = ok(
        r#"component A() { let x = signal(1); <view><input placeholder="\u{221e}" /><span>"\u{25c0} {x.get()}"</span></view> }"#,
    );
    assert!(out.contains(r#"\u{221e}"#), "{out}");
    assert!(out.contains(r#"\u{25c0}"#), "{out}");
}

#[test]
fn if_else_if_else() {
    let out = ok(
        "component A() { let n = signal(0); <view>if n.get() == 0 { <b>\"0\"</b> } else if n.get() == 1 { <b>\"1\"</b> } else { <b>\"2\"</b> }</view> }",
    );
    assert_eq!(out.matches("__rt::show(").count(), 2);
}

#[test]
fn comments_are_allowed_in_views() {
    ok("component A() { <view>// line\n <b /> /* block */</view> }");
}

#[test]
fn rust_in_strings_and_chars_does_not_confuse_the_scanner() {
    ok(
        "fn f() -> &'static str { \"component X() {\" }\nfn g() { let _c = '{'; let _l: &'static str = \"}\"; }\ncomponent A() { let s = \"view {\"; <view><b>\"{s}\"</b></view> }",
    );
}

#[test]
fn block_expressions_with_statements() {
    let out =
        ok("component A() { let n = signal(1); <view><p>{ let v = n.get(); v + 1 }</p></view> }");
    assert!(out.contains("move || {"), "{out}");
}

#[test]
fn error_mismatched_closing_tag() {
    let src = "component A() {\n    <view>\n        <div>\n            <span>\"x\"</div>\n    </view>\n}\n";
    let (d, text) = err(src);
    assert_eq!(d.message, "mismatched closing tag");
    assert_eq!(pointed(src, &d), "</div>");
    assert!(text.contains("t.rsx:4:22"), "{text}");
    assert!(text.contains("expected `</span>`, found `</div>`"));
    assert!(text.contains("`<span>` opened here"));
}

#[test]
fn error_unclosed_tag() {
    let src = "component A() {\n    <view>\n        <div>\n            \"x\"\n    </view>\n}\n";
    let (d, _) = err(src);
    assert!(d.message.contains("unclosed tag `<div>`"), "{}", d.message);
    assert_eq!(pointed(src, &d), "<div");
    assert_eq!(d.position(src), (3, 9));
}

#[test]
fn error_unquoted_text() {
    let src = "component A() { <view><p>hello world</p></view> }";
    let (d, text) = err(src);
    assert!(d.message.contains("quoted string"));
    assert!(pointed(src, &d).starts_with("hello"));
    assert!(text.contains("help: write it as \"text\""));
}

#[test]
fn error_unterminated_string() {
    let src = "component A() { <view><p>\"oops</p></view> }";
    let (d, _) = err(src);
    assert!(
        d.message.contains("unterminated string") || d.message.contains("unclosed"),
        "{}",
        d.message
    );
}

#[test]
fn error_unclosed_brace_in_expression() {
    let src = "component A() { <view><p>{foo(</p> }</view>";
    let (d, _) = err(src);
    assert!(
        d.message.contains("unclosed `(`") || d.message.contains("mismatched"),
        "{}",
        d.message
    );
}

#[test]
fn error_invalid_rust_expression_points_inside_the_braces() {
    let src = "component A() {\n    let n = signal(0);\n    <view><p>{n.get() +}</p></view>\n}\n";
    let (d, text) = err(src);
    assert!(d.message.contains("expected"), "{}", d.message);
    assert_eq!(d.position(src).0, 3, "{text}");
}

#[test]
fn error_invalid_rust_in_setup() {
    let src = "component A() {\n    let = 5;\n    <view><p /></view>\n}\n";
    let (d, _) = err(src);
    assert_eq!(d.position(src).0, 2);
}

#[test]
fn error_missing_view() {
    let (d, _) = err("component A() { let x = 1; }");
    assert!(d.message.contains("no `<view>`"), "{}", d.message);
}

#[test]
fn error_for_without_key() {
    let src = "component A() { <view>for x in 0..3 { <b /> }</view> }";
    let (d, text) = err(src);
    assert!(d.message.contains("needs a `key`"), "{}", d.message);
    assert!(text.contains("key todo.id"));
}

#[test]
fn if_let_becomes_a_switch_on_the_value() {
    let out = ok(
        "component A() { <view> if let Some(x) = Some(1u8) { <b>\"{x}\"</b> } else { <i /> } </view> }",
    );
    assert!(out.contains("switch("), "{out}");
    assert!(out.contains("if let Some(x) ="), "{out}");
}

#[test]
fn error_if_let_without_a_value() {
    let (d, _) = err("component A() { <view>if let Some(x) { <b /> }</view> }");
    assert!(d.message.contains("`if let`"), "{}", d.message);
}

#[test]
fn match_becomes_a_switch_on_the_value() {
    let out = ok(
        "component A() { <view> match Some(1u8) { Some(x) if x > 1 => { <b>\"{x}\"</b> } Some(_) => { <i /> }, None => {} } </view> }",
    );
    assert!(out.contains("switch("), "{out}");
    assert!(out.contains("Some(x) if (x > 1) =>"), "{out}");
}

#[test]
fn error_match_arm_without_braces() {
    let (d, _) = err("component A() { <view>match 1 { _ => <b /> }</view> }");
    assert!(d.message.contains("must be in `{ }`"), "{}", d.message);
}

#[test]
fn error_unsupported_while() {
    let (d, _) = err("component A() { <view>while true { }</view> }");
    assert!(d.message.contains("`while` is not supported"));
}

#[test]
fn error_bad_attribute_value() {
    let src = "component A() { <view><p id=5 /></view> }";
    let (d, _) = err(src);
    assert!(d.message.contains("must be a \"string\" or a {expression}"), "{}", d.message);
    assert_eq!(pointed(src, &d), "5");
}

#[test]
fn error_unknown_directive() {
    let (d, _) = err("component A() { <view><p foo:bar={1} /></view> }");
    assert!(d.message.contains("unknown directive"));
}

#[test]
fn directives_on_a_component_fill_its_attrs() {
    let out = ok(
        "component A() { <view><Card title=\"t\" on:click={|| ()} aria-label=\"x\" attr:id=\"c\" /></view> }",
    );
    assert!(out.contains("title: ::core::convert::Into::into(\"t\"),"), "{out}");
    assert!(out.contains("attrs: ::yawn::ui::Attrs::default()"), "{out}");
    assert!(out.contains(".on(\"click\", (|| ()))"), "{out}");
    assert!(out.contains(".attr(\"aria-label\", || \"x\")"), "{out}");
    assert!(out.contains(".attr(\"id\", || \"c\")"), "{out}");
}

#[test]
fn error_unknown_directive_on_component() {
    let src = "component A() { <view><Card foo:bar={1} /></view> }";
    let (d, _) = err(src);
    assert!(d.message.contains("unknown directive"));
    assert_eq!(pointed(src, &d), "foo:bar");
}

#[test]
fn error_spread_on_component() {
    let src = "component A(attrs: Attrs) { <view><Card {..attrs} /></view> }";
    let (d, _) = err(src);
    assert!(d.message.contains("only works on HTML elements"), "{}", d.message);
    assert_eq!(pointed(src, &d), "{..");
}

#[test]
fn spread_binds_after_the_own_attributes() {
    let out = ok("component A(attrs: Attrs) { <view><p {..attrs} id={1} /></view> }");
    let (id, spread) = (out.find("\"id\"").unwrap(), out.find(".apply(").unwrap());
    assert!(id < spread, "{out}");
}

#[test]
fn error_stray_closing_tag() {
    let (d, _) = err("component A() { <view></b></view> }");
    assert!(d.message.contains("unexpected closing tag"));
}

#[test]
fn error_unmatched_brace_in_string() {
    let (d, text) = err("component A() { <view><p>\"a } b\"</p></view> }");
    assert!(d.message.contains("unmatched `}`"));
    assert!(text.contains("`}}`"));
}

#[test]
fn error_bad_component_params() {
    let (d, _) = err("component A(x) { <view><b /></view> }");
    assert!(!d.message.is_empty());
}

#[test]
fn error_empty_expression() {
    let (d, _) = err("component A() { <view><p>{}</p></view> }");
    assert!(d.message.contains("empty expression"));
}

#[test]
fn source_map_points_generated_expressions_back_to_the_rsx_file() {
    let src = "component A() {\n    let n = signal(0);\n    <view>\n        <p>\"v = {n.get() + 1}\"</p>\n    </view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    // Find the generated line holding the interpolated expression and a column inside it.
    for (i, line) in c.rust.lines().enumerate() {
        if let Some(col) = line.find("n.get() + 1") {
            let (l, cc) = c.map.map(i as u32 + 1, col as u32 + 1).unwrap();
            assert_eq!(l, 4);
            let want = src.lines().nth(3).unwrap().find("n.get() + 1").unwrap() as u32 + 1;
            assert_eq!(cc, want);
            return;
        }
    }
    panic!("expression not found in\n{}", c.rust);
}

#[test]
fn source_map_setup_code_keeps_lines_and_columns() {
    let src = "component A() {\n    let total = 1 + 2;\n    <view><b /></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    for (i, line) in c.rust.lines().enumerate() {
        if let Some(col) = line.find("let total") {
            let (l, cc) = c.map.map(i as u32 + 1, col as u32 + 1).unwrap();
            assert_eq!((l, cc), (2, 5));
            return;
        }
    }
    panic!("setup code missing");
}

#[test]
fn source_map_covers_parameter_names_and_types() {
    // hover on `class` (the name, not only its type) must reach the generated field
    let src = "component Wave(mut class: &'static str, n: u32) {\n    <view><b /></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    assert!(c.rust.contains("pub class: &'static str,"), "{}", c.rust);
    for (name, want_col) in [
        ("class", src.find("class").unwrap() as u32 + 1),
        ("n: u32", src.find("n: u32").unwrap() as u32 + 1),
    ] {
        let (i, col) = c
            .rust
            .lines()
            .enumerate()
            .find_map(|(i, l)| l.find(&format!("pub {name}")).map(|c| (i, c + 4)))
            .unwrap();
        let (l, cc) = c.map.map(i as u32 + 1, col as u32 + 1).unwrap();
        assert_eq!((l, cc), (1, want_col), "{name}");
    }
}

#[test]
fn source_map_roundtrips_as_text() {
    let c = compile("component A() { <view><b /></view> }", "src/a.rsx").unwrap();
    let text = c.map.to_text();
    assert_eq!(yawn_rsx::SourceMap::parse(&text).unwrap(), c.map);
}

#[test]
fn style_block_is_collected_and_not_part_of_setup() {
    let src = "component A() {\n    let n = 1;\n    <view><b class=\"x\" /><style>\n        .x { color: red; }\n    </style></view>\n}\ncomponent B() {\n    <view><p /><style> p { margin: 0 } </style></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    let (a, b) =
        (yawn_rsx::scope::attribute("t.rsx", "A"), yawn_rsx::scope::attribute("t.rsx", "B"));
    assert!(c.css.contains(&format!("/* t.rsx: A */\n.x[{a}] {{ color: red; }}")), "{}", c.css);
    assert!(c.css.contains(&format!("/* t.rsx: B */\np[{b}] {{ margin: 0 }}")), "{}", c.css);
    assert!(!c.rust.contains("color: red"));
    assert!(c.rust.contains("let n = 1;"));
}

#[test]
fn the_elements_of_a_component_with_style_carry_its_attribute() {
    let attr = yawn_rsx::scope::attribute("t.rsx", "Card");
    let src = "component Card(title: String, open: Sig<bool>) {\n    <view>\n        <section class=\"card\">\n            <h2>{title}</h2>\n            <p>\"static\"</p>\n            <Badge />\n            <button on:click={move || open.set(true)}>\"x\"</button>\n        </section>\n    <style> .card { padding: 1rem; } </style></view>\n}\n";
    let out = ok(src);
    assert!(out.contains(&format!("__rt::attr(__e2, \"{attr}\", \"\");")), "{out}");
    for tag in ["h2", "p", "button"] {
        assert!(out.contains(&format!("<{tag} {attr}=\\\"\\\">")), "{tag}: {out}");
    }
    assert_eq!(out.matches(&attr).count(), 4, "{out}");
}

#[test]
fn an_element_with_dynamic_attributes_carries_it_too() {
    let attr = yawn_rsx::scope::attribute("t.rsx", "A");
    let src = "component A(on: bool) {\n    <view> <div class={if on { \"a\" } else { \"b\" }} data-x={on}>\"t\"</div> <style> div { x: y } </style></view>\n}\n";
    let out = ok(src);
    assert!(out.contains(&format!("<div {attr}=\\\"\\\">")), "{out}");
}

#[test]
fn a_component_without_style_and_a_server_view_are_not_marked() {
    let out = ok("component A() {\n    <view><p>\"x\"</p></view>\n}\n");
    assert!(!out.contains("data-y-"), "{out}");
    let out = ok(
        "component A() {\n    <view><p>\"x\"</p><style> p { x: y } </style></view>\n}\ncomponent B() {\n    <view><p>\"x\"</p></view>\n}\n",
    );
    let attr_a = yawn_rsx::scope::attribute("t.rsx", "A");
    assert_eq!(out.matches(&attr_a).count(), 1, "{out}");
    let b = out.split("pub struct B").nth(1).unwrap();
    assert!(!b.contains("data-y-"), "{out}");
}

#[test]
fn generic_component() {
    let src = "component List<T: Clone, F: Fn(T) -> View>(items: Vec<T>, row: F, sep: String = \", \".into()) { <view><b /></view> }";
    let out = ok(src);
    assert!(out.contains("pub struct List<T: Clone, F: Fn(T) -> View> {"), "{out}");
    assert!(out.contains("impl<T: Clone, F: Fn(T) -> View> List<T, F> {"), "{out}");
    assert!(
        out.contains("impl<T: Clone, F: Fn(T) -> View> ::yawn::ui::Component for List<T, F> {"),
        "{out}"
    );
    let h = &yawn_rsx::parser::headers(src)[0];
    assert_eq!((h.name.as_str(), h.defaults.as_slice()), ("List", ["sep".to_string()].as_slice()));
    assert_eq!(h.params.len(), 3, "the parentheses of `Fn(T)` are not the props");
}

#[test]
fn generic_component_errors() {
    let src = "component A<T = u8>(x: T) { <view><b /></view> }";
    let (d, _) = err(src);
    assert!(d.message.contains("has no default"), "{}", d.message);
    assert_eq!(pointed(src, &d), "=");
    let src = "component A<T U>(x: T) { <view><b /></view> }";
    let (d, _) = err(src);
    assert_eq!(pointed(src, &d), "U", "{}", d.message);
    let (d, _) = err("component A<T(x: T) { <view><b /></view> }");
    assert_eq!(d.message, "unclosed `<`");
    for (src, name) in [
        ("component A<T>() { <view><b /></view> }", "T"),
        ("component A<'a, T>(x: T) { <view><b /></view> }", "'a"),
        // a bound of another parameter decides nothing: the struct's fields have to hold `T`
        ("component A<T, F: Fn(T)>(f: F) { <view><b /></view> }", "T"),
    ] {
        let (d, _) = err(src);
        assert_eq!(d.message, format!("`{name}` isn't in the type of any prop"));
        assert_eq!(pointed(src, &d), name);
    }
    let src = "component A<T>(x: T) where T: { <view><b /></view> }";
    assert!(ok(src).contains("A<T> where T:\n {"), "an empty bound list is valid Rust");
    let src = "component A<T>(x: T) where T Clone { <view><b /></view> }";
    let (d, _) = err(src);
    assert_eq!(pointed(src, &d), "Clone", "{}", d.message);
}

#[test]
fn generic_component_with_where() {
    let src = "component A<'a, T, F>(x: &'a T, f: F)\nwhere\n    F: Fn(&T) -> String + 'static, // f\n{\n    <view><b /></view>\n}";
    let out = ok(src);
    assert!(
        out.contains("pub struct A<'a, T, F> where\n    F: Fn(&T) -> String + 'static, // f\n {"),
        "{out}"
    );
    assert!(out.contains("impl<'a, T, F> ::yawn::ui::Component for A<'a, T, F> where\n"), "{out}");
}

#[test]
fn props_may_have_defaults() {
    let out = ok(
        "component Tag(label: String, tone: u8 = 3, items: Vec<u8> = vec![1, 2], note: Option<String> = None) { <view><b /></view> }",
    );
    assert!(out.contains("pub tone: u8,"), "{out}");
    assert!(
        out.contains("pub fn __default_tone(_: ::core::marker::PhantomData<Self>) -> u8 { 3 }"),
        "{out}"
    );
    assert!(
        out.contains(
            "pub fn __default_items(_: ::core::marker::PhantomData<Self>) -> Vec<u8> { vec![1, 2] }"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "pub fn __default_note(_: ::core::marker::PhantomData<Self>) -> Option<String> { None }"
        ),
        "{out}"
    );
    assert!(!out.contains("__default_label"), "{out}");
}

#[test]
fn a_prop_left_out_takes_its_default_when_the_component_is_known() {
    let mut known = yawn_rsx::codegen::Registry::new();
    known.insert(
        "Tag".into(),
        yawn_rsx::codegen::Known::defaults(vec!["tone".into(), "note".into()]),
    );
    let src = "component Page() { <view><Tag label=\"a\" tone={5} /></view> }";
    let out = yawn_rsx::compile_with(src, "t.rsx", &known).unwrap().rust;
    assert!(out.contains("tone: (5),"), "{out}");
    assert!(out.contains("note: Tag::__default_note(__d"), "{out}");
    assert!(!out.contains("Tag::__default_tone"), "a prop that was given is not filled in: {out}");
}

#[test]
fn a_prop_filled_by_a_slot_is_not_defaulted_as_well() {
    let mut known = yawn_rsx::codegen::Registry::new();
    known.insert("Box".into(), yawn_rsx::codegen::Known::defaults(vec!["action".into()]));
    let src = "component Page() { <view><Box><template slot=\"action\"><b /></template></Box> <Box /></view> }";
    let out = yawn_rsx::compile_with(src, "t.rsx", &known).unwrap().rust;
    assert_eq!(
        out.matches("action: ").count() - out.matches("action: Box::__default_action(").count(),
        1,
        "a slot fills it once: {out}"
    );
    assert_eq!(
        out.matches("Box::__default_action(").count(),
        1,
        "only the call that left it out takes the default: {out}"
    );
}

#[test]
fn a_default_must_have_a_value() {
    let (d, _) = err("component A(x: u8 = ) { <view><b /></view> }");
    assert!(d.message.contains("default needs a value"), "{}", d.message);
}

#[test]
fn server_fn_has_a_server_and_a_client_version() {
    let src = "use x::Y;\n/// docs\n#[post]\npub async fn add(mut a: i32, b: Vec<(u8, u8)>) -> Option<Y> {\n    a += 1;\n    None\n}\n#[get]\nfn ping() {}\n#[derive(Debug)]\nstruct S;\n";
    let rust = ok(src);
    assert!(rust.contains("/// docs\n#[cfg(not(target_arch = \"wasm32\"))]\n#[allow(clippy::unit_arg, clippy::redundant_closure, unused_parens, unused_braces)]\npub async fn add(mut a: i32, b: Vec<(u8, u8)>) -> ::core::result::Result<Option<Y>, ::yawn::fns::Error> { ::core::result::Result::Ok(async move {\n    a += 1;"), "{rust}");
    assert!(rust.contains("pub async fn add(a: i32, b: Vec<(u8, u8)>) -> ::core::result::Result<Option<Y>, ::yawn::fns::Error> { ::yawn::fns::call::<::yawn::fns::codec::Bits, _, _>(::yawn::fns::Method::Post, ::core::module_path!(), \"add\", &(a, b, )).await }"), "{rust}");
    assert!(
        rust.contains("pub async fn ping() -> ::core::result::Result<(), ::yawn::fns::Error>"),
        "{rust}"
    );
    assert!(rust.contains("let r = ::yawn::fns::route::<::yawn::fns::codec::Bits, _, _>(r, &::yawn::fns::url(::core::module_path!(), \"ping\"), ::yawn::fns::Method::Get, ping);"), "{rust}");
    assert!(
        rust.contains("#[derive(Debug)]\nstruct S;"),
        "any other attribute is plain Rust\n{rust}"
    );
    assert!(!rust.contains("#[post]") && !rust.contains("#[get]"), "{rust}");
    assert!(!ok("#[put] fn x() {}").is_empty() && !ok("fn a() {}").contains("__yawn_server_fns"));
    for (attr, method) in
        [("get", "Get"), ("post", "Post"), ("put", "Put"), ("patch", "Patch"), ("delete", "Delete")]
    {
        let rust = ok(&format!("#[{attr}]\nasync fn f() {{}}"));
        assert!(
            rust.contains(&format!("::yawn::fns::Method::{method}, ::core::module_path!()")),
            "{rust}"
        );
    }
    let c = compile(src, "t.rsx").unwrap();
    let body = c.rust.find("    a += 1;").unwrap();
    let line = c.rust[..body].matches('\n').count() + 1;
    assert_eq!(c.map.map(line as u32, 5), Some((5, 5)), "the body maps to its .rsx lines");
}

#[test]
fn server_fn_errors() {
    let src = "#[post] fn add(a: i32 = 1) {}";
    let (d, _) = err(src);
    assert!(d.message.contains("no default"), "{}", d.message);
    assert_eq!(pointed(src, &d), "a: i32 = 1");
    let src = "#[post] fn add(a: i32) => i32 {}";
    let (d, _) = err(src);
    assert!(d.message.contains("expected `->`"), "{}", d.message);
    let src = "#[post] fn add(a: i32) -> {}";
    let (d, _) = err(src);
    assert_eq!((d.message.as_str(), pointed(src, &d)), ("expected a type after `->`", "->"));
    let (d, _) = err("#[post] fn (a: i32) {}");
    assert!(d.message.contains("name of the server function"), "{}", d.message);
    let (d, _) = err("#[post] fn add(a: i32) -> u8");
    assert!(d.message.contains("has no body"), "{}", d.message);
    let src = "#[post] fn add() { let = 1; }";
    let (d, _) = err(src);
    assert_eq!(pointed(src, &d), "=");

    let src = "#[head] fn ping() {}";
    let (d, _) = err(src);
    assert!(d.message.contains("cannot make a server function"), "{}", d.message);
    assert_eq!(pointed(src, &d), "#[head]");
    let (d, _) = err("#[options] fn ping() {}");
    assert!(d.message.contains("`#[options]`"), "{}", d.message);
    let src = "#[get]\nstruct S;";
    let (d, _) = err(src);
    assert!(d.message.contains("goes before a function"), "{}", d.message);
    assert_eq!(pointed(src, &d), "#[get]");
}

#[test]
fn server_fn_extractors_exist_on_the_server_only() {
    let rust = ok(
        "#[post(headers: axum::http::HeaderMap, who: Who)]\nasync fn add(n: u8) -> u8 {\n    n\n}\n",
    );
    assert!(rust.contains("pub async fn add(n: u8) -> ::core::result::Result<u8, ::yawn::fns::Error> { let headers = match ::yawn::fns::extract::<axum::http::HeaderMap>().await { ::core::result::Result::Ok(v) => v, ::core::result::Result::Err(e) => return ::core::result::Result::Err(e) }; let who = match ::yawn::fns::extract::<Who>().await {"), "{rust}");
    assert!(rust.contains("pub async fn add(n: u8) -> ::core::result::Result<u8, ::yawn::fns::Error> { ::yawn::fns::call::<"), "{rust}");
    let src = "#[post(a: u8 = 1)] fn f() {}";
    let (d, _) = err(src);
    assert!(d.message.contains("no default"), "{}", d.message);
    let (d, _) = err("#[get(a: u8) x] fn f() {}");
    assert!(d.message.contains("ends after the options and extractors"), "{}", d.message);
}

#[test]
fn server_fn_encoding_is_an_option_of_the_attribute() {
    for (name, marker) in
        [("bits", "Bits"), ("json", "Json"), ("postcard", "Postcard"), ("dynamic", "Dynamic")]
    {
        let rust =
            ok(&format!("#[post(encoding = {name})]\nasync fn f(n: u8) -> u8 {{\n    n\n}}\n"));
        assert!(
            rust.contains(&format!("::yawn::fns::call::<::yawn::fns::codec::{marker}, _, _>")),
            "{rust}"
        );
        assert!(
            rust.contains(&format!("::yawn::fns::route::<::yawn::fns::codec::{marker}, _, _>")),
            "{rust}"
        );
    }
    let rust =
        ok("#[get(encoding = json, headers: axum::http::HeaderMap)]\nasync fn f() -> u8 { 1 }\n");
    assert!(
        rust.contains("codec::Json") && rust.contains("extract::<axum::http::HeaderMap>"),
        "{rust}"
    );
    let rust = ok(
        "#[get(headers: axum::http::HeaderMap, encoding = dynamic)]\nasync fn f() -> u8 { 1 }\n",
    );
    assert!(
        rust.contains("codec::Dynamic") && rust.contains("extract::<axum::http::HeaderMap>"),
        "{rust}"
    );
    let src = "#[post(encoding = xml)] fn f() {}";
    let (d, _) = err(src);
    assert!(d.message.contains("not an encoding"), "{}", d.message);
    let (d, _) = err("#[post(speed = fast)] fn f() {}");
    assert!(d.message.contains("not an option"), "{}", d.message);
    let (d, _) = err("#[post(encoding = json, encoding = bits)] fn f() {}");
    assert!(d.message.contains("given twice"), "{}", d.message);
}

#[test]
fn server_fn_has_a_pipelined_twin_with_the_default_encoding_only() {
    let rust = ok(
        "#[post]\nasync fn add(mut a: i32, b: Vec<u8>) -> Option<u8> {\n    None\n}\n#[get(encoding = json)]\nasync fn plain(a: u8) -> u8 { a }\n",
    );
    assert!(rust.contains("pub fn add_p(a: impl ::yawn::fns::IntoArg<i32>, b: impl ::yawn::fns::IntoArg<Vec<u8>>) -> ::yawn::fns::Pending<Option<u8>> {"), "{rust}");
    assert!(rust.contains("let a = ::yawn::fns::IntoArg::<i32>::value(a); let b = ::yawn::fns::IntoArg::<Vec<u8>>::value(b); ::yawn::fns::pending(async move { let a = a.await?; let b = b.await?; add(a, b).await })"), "{rust}");
    assert!(rust.contains("let mut args = ::yawn::fns::ArgBuilder::new::<(i32, Vec<u8>, )>(); ::yawn::fns::IntoArg::<i32>::part(a, &mut args); ::yawn::fns::IntoArg::<Vec<u8>>::part(b, &mut args); ::yawn::fns::pipe::<Option<u8>>(::yawn::fns::Method::Post, ::core::module_path!(), \"add\", args) }"), "{rust}");
    assert!(!rust.contains("plain_p"), "only the default encoding can be piped\n{rust}");
    assert!(ok("#[get]\nfn ping() {}").contains("pub fn ping_p() -> ::yawn::fns::Pending<()> {"));
    let none = ok("#[get]\nasync fn ping() -> u8 { 1 }");
    assert!(
        none.contains("let args = ::yawn::fns::ArgBuilder::new::<()>();"),
        "no args, no `mut`\n{none}"
    );
}

#[test]
fn a_server_function_can_end_in_a_view() {
    let out = ok(
        "#[get]\nfn article(slug: String) -> Html {\n    let title = slug.to_uppercase();\n    <view><h1>{title}</h1></view>\n}\n",
    );
    assert!(out.contains("::yawn::fns::Html::render_with(move || {"), "{out}");
    assert!(out.contains("let title = slug.to_uppercase();"), "{out}");
    assert!(
        out.contains(
            "pub async fn article(slug: String) -> ::core::result::Result<Html, ::yawn::fns::Error>"
        ),
        "{out}"
    );
    let out = ok(
        "#[get]\nfn article(slug: String) -> Result<Html, Fail> {\n    let t = load(&slug)?;\n    <view><p>{t}</p></view>\n}\n",
    );
    assert!(out.contains("Ok(::yawn::fns::Html::render_with("), "{out}");
    // a function that does not return `Html` keeps `view` as plain text of its body
    assert!(!ok("#[get]\nfn n() -> i32 { 1 }\n").contains("render_with"));
}

#[test]
fn a_view_return_type_is_the_html_that_travels() {
    let out = ok(
        "#[get]\nfn card() -> View {\n    <view><p>\"x\"</p></view>\n}\n#[get]\nfn two() -> Result<View, String> {\n    <view><p>\"x\"</p></view>\n}\n",
    );
    assert!(
        out.contains("pub async fn card() -> ::core::result::Result<Html, ::yawn::fns::Error>"),
        "{out}"
    );
    assert!(
        out.contains(
            "pub async fn two() -> ::core::result::Result<Result<Html, String>, ::yawn::fns::Error>"
        ),
        "{out}"
    );
    let (d, _) = err("#[get]\nfn card() -> View { 1 }\n");
    assert!(d.message.contains("does not end in `<view>`"), "{}", d.message);
}

fn misses(src: &str) -> Vec<String> {
    yawn_rsx::style_warnings(src, "t.rsx").into_iter().map(|d| d.message).collect()
}

#[test]
fn a_selector_for_an_element_of_a_child_component_is_reported() {
    let src = "component Card() {\n    <view><section class=\"card\"><Badge /></section><style> .card { x: y } .tag { color: red } </style></view>\n}\n";
    assert_eq!(misses(src), ["`.tag` matches no element of `Card`"]);
}

#[test]
fn selectors_that_find_an_element_are_not_reported() {
    let src = "component Card(on: bool) {\n    <view>\n        <section id=\"s\" class=\"card big\" class:open={on}>\n            <h2>\"t\"</h2>\n            <Wrap><p class=\"in\" /></Wrap>\n        </section>\n    <style>\n        section.card.big#s > h2 { a: b }\n        .open:hover, .in::after, p[x] { a: b }\n        .card :global(.tag) { a: b }\n        @media print { .card h2 { a: b } }\n    </style></view>\n}\n";
    assert!(misses(src).is_empty(), "{:?}", misses(src));
}

#[test]
fn a_tag_the_view_does_not_have_is_reported_once() {
    let src = "component Card() {\n    <view><div class=\"a\" /><style> h3 { a: b } h3 { c: d } .a h3 { e: f } </style></view>\n}\n";
    assert_eq!(misses(src), ["`h3` matches no element of `Card`"]);
}

#[test]
fn a_class_computed_at_run_time_is_not_second_guessed() {
    let src = "component Card(c: String) {\n    <view><div class={c} /> <p class=\"x {c}\" /><style> .anything { a: b } p { c: d } .x { e: f } </style></view>\n}\n";
    assert!(misses(src).is_empty(), "{:?}", misses(src));
}

#[test]
fn the_report_points_at_the_selector() {
    let src = "component Card() {\n    <view><b /><style>\n        .tag { x: y }\n    </style></view>\n}\n";
    let d = yawn_rsx::style_warnings(src, "t.rsx").remove(0);
    assert_eq!(&src[d.span.clone()], ".tag");
}

#[test]
fn the_props_that_take_any_convertible_value_are_those_whose_type_is_not_decided_by_the_caller() {
    let src = "component List<T: Clone, F: Fn(T) -> String, const N: usize>(items: Vec<T>, show: F, sep: String, width: Option<u32>, onpick: Box<dyn Fn(u32)>, gen: impl Fn(), n: [u8; N]) { <view><p /></view> }";
    let h = &yawn_rsx::parser::headers(src)[0];
    assert_eq!(h.into, ["sep".to_string(), "width".to_string()]);
    let h = &yawn_rsx::parser::headers(
        "component Plain(a: u8, b: &'static str) { <view><p /></view> }",
    )[0];
    assert_eq!(h.into, ["b".to_string()], "a bare number takes what it takes");
}

#[test]
fn a_prop_that_takes_any_value_is_converted_but_not_what_needs_its_target() {
    let mut known = yawn_rsx::codegen::Registry::new();
    known.insert(
        "Tag".into(),
        yawn_rsx::codegen::Known { defaults: vec![], into: vec!["width".into(), "id".into()] },
    );
    let src = "component Page() { <view><Tag width={800} id={x.into()} other={5} /> <Tag width={None} id={Default::default()} /></view> }";
    let out = yawn_rsx::compile_with(src, "t.rsx", &known).unwrap().rust;
    assert!(out.contains("width: ::core::convert::Into::into((800)),"), "{out}");
    assert!(out.contains("id: (x.into()),"), "{out}");
    assert!(out.contains("other: (5),"), "{out}");
    assert!(out.contains("width: (None),") && out.contains("id: (Default::default()),"), "{out}");
}

#[test]
fn the_short_form_is_the_view() {
    let long = ok("component A() {\n    let n = 1;\n    <view><b>{n}</b></view>\n}\n");
    let short = ok("component A() {\n    let n = 1;\n    <><b>{n}</b></>\n}\n");
    assert_eq!(long, short);
}

#[test]
fn a_style_may_stand_before_the_markup_in_the_view() {
    let c = compile(
        "component A() {\n    <view>\n        <style>.x { a: b }</style>\n        <b class=\"x\" />\n    </view>\n}\n",
        "t.rsx",
    )
    .unwrap();
    assert!(c.css.contains(".x[data-y-"), "{}", c.css);
}

#[test]
fn a_style_stands_directly_in_the_view() {
    let (d, _) = err("component A() {\n    <view><b /></view>\n    <style>a { b: c }</style>\n}\n");
    assert!(d.message.contains("not next to the view"), "{}", d.message);
    let (d, _) = err("component A() {\n    <view><div><style>a { b: c }</style></div></view>\n}\n");
    assert!(d.message.contains("directly in `<view>`"), "{}", d.message);
    let (d, _) =
        err("component A(on: bool) {\n    <view>if on { <style>a { b: c }</style> }</view>\n}\n");
    assert!(d.message.contains("directly in `<view>`"), "{}", d.message);
    let (d, _) = err(
        "component A() {\n    <view><b /><style>a { b: c }</style><style>d { e: f }</style></view>\n}\n",
    );
    assert!(d.message.contains("one `<style>`"), "{}", d.message);
    let (d, _) =
        err("#[get]\nasync fn f() -> View {\n    <view><b /><style>a { b: c }</style></view>\n}\n");
    assert!(d.message.contains("directly in `<view>`"), "{}", d.message);
}

#[test]
fn the_short_form_holds_a_style_too() {
    let c = compile(
        "component A() {\n    <><b class=\"x\" /><style>.x { a: b }</style></>\n}\n",
        "t.rsx",
    )
    .unwrap();
    assert!(c.css.contains(".x[data-y-"), "{}", c.css);
}

#[test]
fn a_scss_style_is_compiled_and_then_scoped() {
    let src = "component A() {\n    <view><div class=\"card\"><h2 /></div><style lang=\"scss\">\n        $gap: 1rem;\n        .card {\n            padding: $gap;\n            h2 { margin: 0; }\n            &:hover { color: red; }\n        }\n    </style></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    let a = yawn_rsx::scope::attribute("t.rsx", "A");
    assert!(c.css.contains(&format!(".card[{a}] {{\n  padding: 1rem;\n}}")), "{}", c.css);
    assert!(c.css.contains(&format!(".card[{a}] h2[{a}]")), "{}", c.css);
    assert!(c.css.contains(&format!(".card[{a}]:hover")), "{}", c.css);
    assert!(!c.css.contains('$'));
}

#[test]
fn a_sass_style_is_compiled_from_the_indented_syntax() {
    let src = "component A() {\n    <view><div class=\"card\" /><style lang=\"sass\">\n        $gap: 1rem\n        .card\n            padding: $gap\n            &:hover\n                color: red\n    </style></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    let a = yawn_rsx::scope::attribute("t.rsx", "A");
    assert!(c.css.contains(&format!(".card[{a}] {{\n  padding: 1rem;\n}}")), "{}", c.css);
    assert!(c.css.contains(&format!(".card[{a}]:hover")), "{}", c.css);
}

#[test]
fn a_style_with_a_language_it_does_not_know_is_an_error() {
    let src =
        "component A() {\n    <view><b /><style lang=\"less\">.a { b: c }</style></view>\n}\n";
    let (d, text) = err(src);
    assert_eq!(pointed(src, &d), "less");
    assert!(text.contains("css"), "{text}");
    let src = "component A() {\n    <view><b /><style scoped>.a { b: c }</style></view>\n}\n";
    let (d, _) = err(src);
    assert_eq!(pointed(src, &d), "scoped");
}

#[test]
fn a_scss_error_points_at_the_style() {
    let src = "component A() {\n    <view><b /><style lang=\"scss\">.a { color: $missing; }</style></view>\n}\n";
    let (d, _) = err(src);
    assert!(pointed(src, &d).contains("$missing"), "{}", pointed(src, &d));
}

#[test]
fn the_blocks_of_a_component_are_checked() {
    let (d, _) = err("component A() {\n    <view><b /></view>\n    <view><i /></view>\n}\n");
    assert!(d.message.contains("one `<view>`"), "{}", d.message);
    let (d, _) = err("component A() {\n    <view><b /></view>\n    let x = 1;\n    <i />\n}\n");
    assert!(d.message.contains("after the view"), "{}", d.message);
    let (d, _) = err("component A() {\n    <view><b /><style>a { b: c }</view>\n}\n");
    assert!(d.message.contains("unclosed `<style>`"), "{}", d.message);
    let (d, _) = err("component A() {\n    <view><b /></view>\n    let x = 1;\n}\n");
    assert!(d.message.contains("after the view"), "{}", d.message);
    let (d, _) = err("component A() {\n    let x = 1;\n}\n");
    assert!(d.message.contains("no `<view>`"), "{}", d.message);
    let (d, _) = err("component A() {\n    <view class=\"a\"><b /></view>\n}\n");
    assert!(d.message.contains("takes no attributes"), "{}", d.message);
}

#[test]
fn a_comparison_before_the_view_is_code() {
    let out = ok(
        "component A() {\n    let big = 3 < 5;\n    let v = Vec::<u8>::new();\n    <view><b>{big}</b></view>\n}\n",
    );
    assert!(out.contains("let big = 3 < 5;"), "{out}");
}

#[test]
fn the_css_of_a_style_may_hold_quotes_and_slashes() {
    let src = "component A() {\n    <view><b class=\"x\" /><style>.x::after { content: \"'\"; background: url(//cdn.example/a.png); }</style></view>\n}\n";
    let c = compile(src, "t.rsx").unwrap();
    assert!(c.css.contains("url(//cdn.example/a.png)"), "{}", c.css);
}

#[test]
fn a_style_with_slashes_does_not_hide_the_components_after_it() {
    let src = "component A() {\n    <view><b /><style>.x { background: url(//cdn.example/a.png); }</style></view>\n}\ncomponent B(n: u32) {\n    <view><i /></view>\n}\n";
    let names: Vec<_> = yawn_rsx::parser::headers(src).into_iter().map(|h| h.name).collect();
    assert_eq!(names, ["A", "B"]);
}
