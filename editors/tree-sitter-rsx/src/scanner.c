// External scanner for tree-sitter-rsx: Rust and CSS fragments are consumed as opaque tokens.
#include "tree_sitter/parser.h"
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

enum Token { RUST_TOPLEVEL, RUST_SETUP, RUST_EXPR, RUST_HEAD, RUST_FOR_HEAD, CSS_CONTENT, STRING_TEXT, RUST_TYPE, JS_CONTENT, JS_CAPTURE };

// `carry` is the bracket depth a Rust fragment had when a `js { }` block cut it in two; the next
// fragment goes on from there.
typedef struct { int carry; } State;

void *tree_sitter_rsx_external_scanner_create(void) { return calloc(1, sizeof(State)); }
void tree_sitter_rsx_external_scanner_destroy(void *p) { free(p); }
unsigned tree_sitter_rsx_external_scanner_serialize(void *p, char *b) {
  State *s = p;
  b[0] = (char)(s->carry > 100 ? 100 : s->carry);
  return 1;
}
void tree_sitter_rsx_external_scanner_deserialize(void *p, const char *b, unsigned n) {
  State *s = p;
  s->carry = n > 0 ? (int)b[0] : 0;
}

static inline void adv(TSLexer *l) { l->advance(l, false); }
static inline bool eof(TSLexer *l) { return l->eof(l); }
static bool is_ws(int32_t c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r'; }
static bool is_id_start(int32_t c) { return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' || c > 127; }
static bool is_id(int32_t c) { return is_id_start(c) || (c >= '0' && c <= '9'); }

// After the opening quote: consume up to and including the closing one.
static void skip_string(TSLexer *l, int32_t q) {
  while (!eof(l)) {
    if (l->lookahead == '\\') { adv(l); if (!eof(l)) adv(l); continue; }
    if (l->lookahead == q) { adv(l); return; }
    adv(l);
  }
}

static void skip_raw_string(TSLexer *l) {  // at the first '#' or '"' after `r`
  int hashes = 0;
  while (l->lookahead == '#') { hashes++; adv(l); }
  if (l->lookahead != '"') return;
  adv(l);
  while (!eof(l)) {
    if (l->lookahead == '"') {
      adv(l);
      int n = 0;
      while (n < hashes && l->lookahead == '#') { n++; adv(l); }
      if (n == hashes) return;
    } else adv(l);
  }
}

// At '\'': a char literal or a lifetime.
static void skip_char_or_lifetime(TSLexer *l) {
  adv(l);
  if (l->lookahead == '\\') { adv(l); while (!eof(l) && l->lookahead != '\'') adv(l); if (!eof(l)) adv(l); return; }
  if (eof(l)) return;
  adv(l);
  if (l->lookahead == '\'') { adv(l); return; }
  while (is_id(l->lookahead)) adv(l);
}

// After `js`: whitespace, optional `( ... )` captures, whitespace, then `{`.
static bool js_block_ahead(TSLexer *l) {
  while (is_ws(l->lookahead)) adv(l);
  if (l->lookahead == '(') {
    int d = 0;
    while (!eof(l)) {
      int32_t c = l->lookahead;
      if (c == '"') { adv(l); skip_string(l, c); continue; }
      if (c == '(') d++;
      if (c == ')') { d--; if (d == 0) { adv(l); break; } }
      adv(l);
    }
    while (is_ws(l->lookahead)) adv(l);
  }
  return l->lookahead == '{';
}

static bool js_regex_allowed(int32_t prev, bool prev_kw) {
  if (prev_kw || prev == 0) return true;
  return prev == '(' || prev == ',' || prev == '=' || prev == ':' || prev == '[' || prev == '!' || prev == '&' ||
         prev == '|' || prev == '?' || prev == '{' || prev == '}' || prev == ';' || prev == '+' || prev == '-' ||
         prev == '*' || prev == '%' || prev == '<' || prev == '>' || prev == '~' || prev == '^';
}

static bool js_keyword_before_regex(const char *w) {
  return strcmp(w, "return") == 0 || strcmp(w, "typeof") == 0 || strcmp(w, "case") == 0 || strcmp(w, "in") == 0 ||
         strcmp(w, "of") == 0 || strcmp(w, "void") == 0 || strcmp(w, "yield") == 0 || strcmp(w, "await") == 0 ||
         strcmp(w, "delete") == 0 || strcmp(w, "new") == 0 || strcmp(w, "else") == 0 || strcmp(w, "do") == 0;
}

static void js_body(TSLexer *l);

// After the opening backtick: up to and including the closing one, `${ }` holes included.
static void js_template(TSLexer *l) {
  while (!eof(l)) {
    int32_t c = l->lookahead;
    if (c == '\\') { adv(l); if (!eof(l)) adv(l); continue; }
    if (c == '`') { adv(l); return; }
    if (c == '$') {
      adv(l);
      if (l->lookahead == '{') {
        adv(l);
        js_body(l);
        if (l->lookahead == '}') adv(l);
      }
      continue;
    }
    adv(l);
  }
}

// JavaScript up to an unmatched `}`, which is left unread. Strings, templates, comments and
// regular expression literals are skipped whole.
static void js_body(TSLexer *l) {
  int depth = 0;
  int32_t prev = 0;
  bool prev_kw = false;
  while (!eof(l)) {
    int32_t c = l->lookahead;
    if (is_ws(c)) { adv(l); continue; }
    if (c == '"' || c == '\'') { adv(l); skip_string(l, c); prev = c; prev_kw = false; continue; }
    if (c == '`') { adv(l); js_template(l); prev = c; prev_kw = false; continue; }
    if (c == '/') {
      adv(l);
      if (l->lookahead == '/') { while (!eof(l) && l->lookahead != '\n') adv(l); continue; }
      if (l->lookahead == '*') {
        adv(l);
        while (!eof(l)) { if (l->lookahead == '*') { adv(l); if (l->lookahead == '/') { adv(l); break; } } else adv(l); }
        continue;
      }
      if (js_regex_allowed(prev, prev_kw)) {
        bool class_open = false;
        while (!eof(l) && l->lookahead != '\n') {
          int32_t r = l->lookahead;
          if (r == '\\') { adv(l); if (!eof(l)) adv(l); continue; }
          if (r == '[') class_open = true;
          else if (r == ']') class_open = false;
          else if (r == '/' && !class_open) { adv(l); break; }
          adv(l);
        }
        while (is_id(l->lookahead)) adv(l);
        prev = ')'; prev_kw = false;
        continue;
      }
      prev = '/'; prev_kw = false;
      continue;
    }
    if (c == '(' || c == '[' || c == '{') { depth++; adv(l); prev = c; prev_kw = false; continue; }
    if (c == ')' || c == ']' || c == '}') {
      if (depth == 0 && c == '}') return;
      if (depth > 0) depth--;
      adv(l); prev = c; prev_kw = false; continue;
    }
    if (is_id_start(c) || (c >= '0' && c <= '9')) {
      char w[12];
      int n = 0;
      while (is_id(l->lookahead)) { if (n < 11) w[n++] = (char)l->lookahead; adv(l); }
      w[n] = 0;
      prev = 'a';
      prev_kw = js_keyword_before_regex(w);
      continue;
    }
    adv(l); prev = c; prev_kw = false;
  }
}

typedef enum { STOP_UNMATCHED, STOP_VIEW, STOP_COMPONENT, STOP_BRACE, STOP_KEY } Stop;

// Reads an identifier into buf (truncated), consuming it all.
static int read_ident(TSLexer *l, char *buf, int cap) {
  int n = 0;
  while (is_id(l->lookahead)) { if (n < cap - 1) buf[n] = (char)l->lookahead; n++; adv(l); }
  buf[n < cap ? n : cap - 1] = 0;
  return n;
}

// After a `/` that was just consumed: whether `style>` follows, which makes it the end of a `<style>`.
static bool style_end(TSLexer *l) {
  const char *w = "style>";
  for (int i = 0; w[i]; i++) {
    if (l->lookahead != (int32_t)w[i]) return false;
    adv(l);
  }
  return true;
}

// Core: consume Rust (or CSS when `css`) text until a stop condition at nesting depth 0.
// The token ends (mark_end) where the stop begins. Returns true if a non-empty token was made.
static bool scan(TSLexer *l, Stop stop, bool css, bool split_js, State *st) {
  int depth = split_js ? st->carry : 0;
  if (split_js) st->carry = 0;
  int32_t prev_sig = 0;
  bool prev_pub = false;
  bool any = false;
  bool marked = false;  // the token end has moved past at least one character
  bool line_start = true;  // only whitespace so far on this line
  l->mark_end(l);
  while (!eof(l)) {
    int32_t c = l->lookahead;
    bool at_line_start = line_start;
    if (c == '\n') line_start = true;
    else if (!is_ws(c)) line_start = false;
    int32_t before = prev_sig;
    if (!is_ws(c)) prev_sig = c;
    if (css) {
      // the text of a `<style>` is not read at all: it ends at `</style>`
      adv(l);
      if (c == '<' && l->lookahead == '/') {
        adv(l);
        if (style_end(l)) return marked;
      }
      any = true; marked = true; l->mark_end(l);
      continue;
    }
    if (stop == STOP_VIEW && c == '<' && depth == 0 && (before == 0 || before == ';' || before == '}' || before == '{')) {
      // `<view>`, `<>` and `<style` start the blocks that end a component
      adv(l);
      bool block = l->lookahead == '>';
      if (!block && is_id_start(l->lookahead)) {
        char id[8];
        int n = read_ident(l, id, sizeof id);
        block = ((n == 4 && strcmp(id, "view") == 0) || (n == 5 && strcmp(id, "style") == 0)) &&
                (is_ws(l->lookahead) || l->lookahead == '>');
      }
      if (block) return marked;
      any = true; marked = true; l->mark_end(l);
      continue;
    }
    if (c == '"') { adv(l); skip_string(l, c); any = true; marked = true; l->mark_end(l); continue; }
    if (c == '\'' && !css) { skip_char_or_lifetime(l); any = true; marked = true; l->mark_end(l); continue; }
    if (c == '/') {
      adv(l);
      if (l->lookahead == '/' || l->lookahead == '*') {
        // comment: re-enter via a small inline copy
        if (l->lookahead == '/') { while (!eof(l) && l->lookahead != '\n') adv(l); }
        else {
          adv(l);
          int d = 1;
          while (!eof(l) && d > 0) {
            if (l->lookahead == '/') { adv(l); if (l->lookahead == '*') { adv(l); d++; } }
            else if (l->lookahead == '*') { adv(l); if (l->lookahead == '/') { adv(l); d--; } }
            else adv(l);
          }
        }
      }
      any = true; marked = true; l->mark_end(l); continue;
    }
    if (c == '(' || c == '[' || c == '{') {
      if (c == '{' && depth == 0 && stop == STOP_BRACE) return marked;
      if (c == '{' && depth == 0 && stop == STOP_KEY) return marked;
      depth++; adv(l); any = true; marked = true; l->mark_end(l); prev_pub = false; continue;
    }
    if (c == ')' || c == ']' || c == '}') {
      if (depth == 0) return marked;
      depth--; adv(l); any = true; marked = true; l->mark_end(l); prev_pub = false; continue;
    }
    if (!css && is_id_start(c)) {
      bool boundary_free = depth == 0;
      char id[16];
      // mark before the identifier so a stop keeps the token short of it
      if ((boundary_free || split_js) && !prev_pub) l->mark_end(l);
      int n = read_ident(l, id, sizeof id);
      if (split_js && n == 2 && id[0] == 'j' && id[1] == 's' && before != '.' && !prev_pub && js_block_ahead(l)) {
        if (!marked) return false;
        st->carry = depth;
        return true;
      }
      if (n == 1 && (id[0] == 'r' || id[0] == 'b' || id[0] == 'c') && (l->lookahead == '"' || (id[0] == 'r' && l->lookahead == '#'))) {
        if (id[0] == 'r') skip_raw_string(l); else { adv(l); skip_string(l, '"'); }
        any = true; marked = true; l->mark_end(l); continue;
      }
      if (n == 2 && id[0] == 'b' && id[1] == 'r' && (l->lookahead == '"' || l->lookahead == '#')) { skip_raw_string(l); any = true; marked = true; l->mark_end(l); continue; }
      if (boundary_free) {
        if (stop == STOP_COMPONENT && n == 9 && strcmp(id, "component") == 0) {
          // `component Name`, or a `component` that starts a line and is not finished yet (a name still to type, a
          // lower-case one): it is the keyword all the same, and must not swallow the components after it
          while (is_ws(l->lookahead)) adv(l);
          if ((l->lookahead >= 'A' && l->lookahead <= 'Z') || at_line_start) return marked;
        }
        if (stop == STOP_KEY && n == 3 && strcmp(id, "key") == 0 && any) {
          if (is_ws(l->lookahead)) return marked;
        }
        prev_pub = (n == 3 && strcmp(id, "pub") == 0);
      }
      any = true;
      // The identifier is part of the token unless a stop fired above; after `pub` the end stays
      // before it, in case `component` follows.
      if (!prev_pub) { marked = true; l->mark_end(l); }
      continue;
    }
    if (prev_pub && is_ws(c)) { adv(l); continue; }
    prev_pub = false;
    adv(l); any = true; marked = true; l->mark_end(l);
  }
  return marked;
}

// A type in a parameter list: up to a `,` or `)` outside any brackets. `<` `>` nest too, except the
// `>` of `->`. Trailing whitespace is left out of the token.
static bool scan_type(TSLexer *l) {
  int depth = 0;
  bool marked = false;
  l->mark_end(l);
  while (!eof(l)) {
    int32_t c = l->lookahead;
    if (depth == 0 && (c == ',' || c == ')' || c == '>' || c == '{')) return marked;
    if (c == '"') { adv(l); skip_string(l, c); marked = true; l->mark_end(l); continue; }
    if (c == '\'') { skip_char_or_lifetime(l); marked = true; l->mark_end(l); continue; }
    if (c == '-') {
      adv(l);
      if (l->lookahead == '>') adv(l);
      marked = true; l->mark_end(l); continue;
    }
    if (c == '(' || c == '[' || c == '{' || c == '<') depth++;
    else if (c == ')' || c == ']' || c == '}' || c == '>') depth--;
    adv(l);
    if (!is_ws(c)) { marked = true; l->mark_end(l); }
  }
  return marked;
}

bool tree_sitter_rsx_external_scanner_scan(void *p, TSLexer *l, const bool *valid) {
  State *st = p;
  if (valid[STRING_TEXT]) {
    // text inside a string literal, up to a quote, interpolation or escape
    bool any = false;
    while (!eof(l)) {
      int32_t c = l->lookahead;
      if (c == '"' || c == '\\') break;
      if (c == '{') {
        l->mark_end(l);
        adv(l);
        if (l->lookahead == '{') { adv(l); any = true; l->mark_end(l); continue; }
        return any && (l->result_symbol = STRING_TEXT, true);
      }
      adv(l); any = true;
    }
    if (any) { l->mark_end(l); l->result_symbol = STRING_TEXT; }
    return any;
  }
  if (valid[JS_CONTENT] && !valid[RUST_TOPLEVEL] && !valid[RUST_TYPE]) {
    while (is_ws(l->lookahead)) l->advance(l, true);
    if (l->lookahead == '}' || eof(l)) return false;
    l->mark_end(l);
    js_body(l);
    l->mark_end(l);
    l->result_symbol = JS_CONTENT;
    return true;
  }
  // Rust and CSS tokens do not start with whitespace.
  while (is_ws(l->lookahead)) l->advance(l, true);
  if (valid[RUST_TYPE]) {
    if (!scan_type(l)) return false;
    l->result_symbol = RUST_TYPE;
    return true;
  }
  Stop stop;
  enum Token tok;
  bool css = false;
  if (valid[RUST_TOPLEVEL]) { tok = RUST_TOPLEVEL; stop = STOP_COMPONENT; }
  else if (valid[RUST_SETUP]) { tok = RUST_SETUP; stop = STOP_VIEW; }
  else if (valid[CSS_CONTENT]) { tok = CSS_CONTENT; stop = STOP_UNMATCHED; css = true; }
  else if (valid[RUST_FOR_HEAD]) { tok = RUST_FOR_HEAD; stop = STOP_KEY; }
  else if (valid[RUST_HEAD]) { tok = RUST_HEAD; stop = STOP_BRACE; }
  else if (valid[RUST_EXPR]) { tok = RUST_EXPR; stop = STOP_UNMATCHED; }
  else if (valid[JS_CAPTURE]) { tok = JS_CAPTURE; stop = STOP_UNMATCHED; }
  else return false;
  if (tok == RUST_TOPLEVEL && eof(l)) return false;
  if (!scan(l, stop, css, tok == RUST_EXPR || tok == RUST_SETUP, st)) return false;
  l->result_symbol = tok;
  return true;
}
