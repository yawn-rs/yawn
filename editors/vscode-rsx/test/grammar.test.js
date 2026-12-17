const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert');
const textmate = require('vscode-textmate');
const oniguruma = require('vscode-oniguruma');

const grammars = path.join(path.dirname(require.resolve('vscode-textmate/package.json')), '..', 'tm-grammars', 'grammars');
const onig = oniguruma
  .loadWASM(fs.readFileSync(require.resolve('vscode-oniguruma/release/onig.wasm')).buffer)
  .then(() => ({
    createOnigScanner: (p) => new oniguruma.OnigScanner(p),
    createOnigString: (s) => new oniguruma.OnigString(s),
  }));

const files = {
  'source.rsx': path.join(__dirname, '../syntaxes/rsx.tmLanguage.json'),
  'source.rust': grammars + '/rust.json',
  'source.css': grammars + '/css.json',
  'source.css.scss': grammars + '/scss.json',
  'source.sass': grammars + '/sass.json',
  'source.js': grammars + '/javascript.json',
};

const registry = new textmate.Registry({
  onigLib: onig,
  loadGrammar: async (scope) =>
    files[scope] ? textmate.parseRawGrammar(fs.readFileSync(files[scope], 'utf8'), files[scope]) : null,
});

async function tokens(src) {
  const grammar = await registry.loadGrammar('source.rsx');
  let state = textmate.INITIAL;
  const out = [];
  for (const line of src.split('\n')) {
    const r = grammar.tokenizeLine(line, state);
    for (const t of r.tokens) out.push({ text: line.slice(t.startIndex, t.endIndex), scopes: t.scopes });
    state = r.ruleStack;
  }
  return out;
}

const has = (toks, text, scope) =>
  toks.some((t) => t.text === text && t.scopes.some((s) => s.startsWith(scope)));

const SAMPLE = `use yawn::ui::prelude::*;

pub component Counter(step: Sig<i32>) {
    let count = signal(0);
    if count.get() > 3 { count.set(0); }
    <view>
        <h1 class="a {count}">"n = {count}"</h1>
        <Stepper step={step} on:click={move || count.update(|n| *n += 1)} />
        for x in xs.get() key x.id {
            <li>"{x}"</li>
        }
        if count.get() > 1 { <b>"x"</b> } else { <i>"y"</i> }
        <button on:click={js { el.focus(); }}>"go"</button>
        <style lang="scss">
            $gap: 1rem;
            .a { padding: $gap; &:hover { color: red; } }
        </style>
    </view>
}

component Short() {
    <>
        <p>"x"</p>
        <style>
            p { margin: 0; }
        </style>
    </>
}

component Indented() {
    <view>
        <p class="a" />
        <style lang="sass">
            $gap: 1rem
            .a
                padding: $gap
        </style>
    </view>
}
`;

(async () => {
  const t = await tokens(SAMPLE);
  assert(has(t, 'component', 'storage.type.component'), 'component keyword');
  assert(has(t, 'Counter', 'entity.name.type.component'), 'component name');
  assert(has(t, 'view', 'entity.name.tag.view'), '<view>');
  assert(has(t, 'h1', 'entity.name.tag'), 'html tag');
  assert(has(t, 'Stepper', 'entity.name.type.component'), 'component tag');
  assert(has(t, 'class', 'entity.other.attribute-name'), 'attribute');
  assert(has(t, 'on:click', 'entity.other.attribute-name.directive'), 'directive');
  assert(has(t, '"', 'string.quoted.double.rsx'), 'markup string');
  assert(has(t, 'for', 'keyword.control.rsx'), 'for in the view');
  assert(has(t, 'key', 'keyword.control.rsx'), 'key in the view');
  assert(has(t, 'else', 'keyword.control.rsx'), 'else in the view');
  assert(has(t, 'li', 'entity.name.tag'), 'markup inside for');
  assert(has(t, 'b', 'entity.name.tag'), 'markup inside if');
  assert(has(t, 'i', 'entity.name.tag'), 'markup inside else');
  assert(has(t, 'style', 'entity.name.tag'), '<style>');
  assert(t.some((x) => x.text.includes('padding') && x.scopes.includes('meta.embedded.block.scss')), 'scss in the style');
  assert(t.some((x) => x.text.includes('margin') && x.scopes.includes('meta.embedded.block.css')), 'css in the short view');
  assert(t.some((x) => x.text.includes('focus') && x.scopes.includes('meta.embedded.block.javascript')), 'js block');
  assert(t.some((x) => x.text.includes('padding') && x.scopes.includes('meta.embedded.block.sass')), 'sass in the style');
  assert(has(t, 'Indented', 'entity.name.type.component'), 'the component after the short view');
  assert(t.some((x) => x.text.includes('signal') && x.scopes.some((s) => s.includes('rust'))), 'rust setup');
  assert(t.some((x) => x.text.includes('update') && x.scopes.includes('meta.embedded.block.rust')), 'rust in an attribute');
  assert(!t.some((x) => x.text.includes('Short') && x.scopes.some((s) => s.startsWith('meta.view'))), 'the next component is outside the view');
  assert(has(t, 'Short', 'entity.name.type.component'), 'the component after one with a style');
  console.log('grammar: ok');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
