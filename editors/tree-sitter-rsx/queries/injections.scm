((rust_toplevel) @injection.content
  (#set! injection.language "rust"))
((rust_setup) @injection.content
  (#set! injection.language "rust")
  (#set! injection.combined))
((rust_expr) @injection.content
  (#set! injection.language "rust"))
((rust_head) @injection.content
  (#set! injection.language "rust"))
((rust_for_head) @injection.content
  (#set! injection.language "rust"))
((style_block
   (style_open (style_attribute (lang_value) @_lang))
   (css_content) @injection.content)
  (#match? @_lang "scss")
  (#set! injection.language "scss"))
((css_content) @injection.content
  (#set! injection.language "css"))
((js_content) @injection.content
  (#set! injection.language "javascript"))
((js_capture) @injection.content
  (#set! injection.language "rust"))
