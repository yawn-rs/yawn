(comment) @comment

["component" "pub" "if" "else" "for" "key" "where" "js"] @keyword

(component name: (component_name) @type)
(param name: (param_name) @variable.parameter)
(param "mut" @keyword)
(param type: (rust_type) @type)
(type_parameters (rust_type) @type)
(where_clause (rust_type) @type)
(component_tag) @type
(tag_name) @tag
(attribute_name) @attribute
(directive) @keyword
(attribute "=" @operator)

(string) @string
(string_content) @string
(escape) @string.escape
(interpolation ["{" "}"] @punctuation.special)

(expression ["{" "}"] @punctuation.special)
(spread ["{" "}"] @punctuation.special)
(spread ".." @operator)
(js_block ["{" "}"] @punctuation.special)
(js_captures ["(" ")"] @punctuation.bracket)
["<" ">" "</" "/>"] @punctuation.bracket
["(" ")" "{" "}"] @punctuation.bracket

[(view_open) (view_close) (view_short_open) (view_short_close) (style_open) (style_close)] @tag
(lang_value) @string
