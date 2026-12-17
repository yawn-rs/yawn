// HTML and CSS intelligence for yawn-lsp. One JSON request per stdin line, one JSON answer per
// stdout line: {id, op, text, line, character} -> {id, result}. `text` is a virtual document in which
// everything that is not HTML (or not CSS) has been blanked out, so positions equal the .rsx positions.
import { createInterface } from 'node:readline';
import { getLanguageService as html } from 'vscode-html-languageservice';
import { getCSSLanguageService as css, getSCSSLanguageService as scss } from 'vscode-css-languageservice';
import { TextDocument } from 'vscode-languageserver-textdocument';
import ts from 'typescript';
import libs from './libs.gen.mjs';

const LIB_DIR = '/lib/';
const files = new Map();
const versions = new Map();
let version = 0;
const js = ts.createLanguageService({
  getScriptFileNames: () => [...files.keys()],
  getScriptVersion: (n) => String(versions.get(n) ?? 0),
  getScriptSnapshot: (n) => {
    const text = files.get(n) ?? (n.startsWith(LIB_DIR) ? libs[n.slice(LIB_DIR.length)] : undefined);
    return text === undefined ? undefined : ts.ScriptSnapshot.fromString(text);
  },
  getCurrentDirectory: () => '/',
  getCompilationSettings: () => ({ allowJs: true, checkJs: false, noEmit: true, target: ts.ScriptTarget.ES2022, lib: ['lib.es2022.d.ts', 'lib.dom.d.ts', 'lib.dom.iterable.d.ts'], types: [] }),
  getDefaultLibFileName: () => LIB_DIR + 'lib.es2022.d.ts',
  fileExists: (n) => files.has(n) || (n.startsWith(LIB_DIR) && n.slice(LIB_DIR.length) in libs),
  readFile: (n) => files.get(n) ?? (n.startsWith(LIB_DIR) ? libs[n.slice(LIB_DIR.length)] : undefined),
  directoryExists: () => true,
  getDirectories: () => [],
});

function jsSetup(text, names) {
  const prelude = ['declare const el: HTMLElement;', 'declare const event: Event;', ...names.map((n) => `declare const ${n}: any;`)].join('\n');
  files.set('/prelude.d.ts', prelude);
  files.set('/block.js', text);
  version++;
  versions.set('/prelude.d.ts', version);
  versions.set('/block.js', version);
}

const KINDS = { keyword: 14, function: 3, method: 2, property: 10, getter: 10, setter: 10, var: 6, let: 6, const: 6, parameter: 6, class: 7, interface: 8, type: 8, enum: 13, module: 9, alias: 18, string: 21, 'primitive type': 25, 'local var': 6, 'local function': 3, 'JSX attribute': 5 };

function jsComplete({ text, line, character, names = [] }) {
  jsSetup(text, names);
  const doc = TextDocument.create('file:///block.js', 'javascript', 0, text);
  const info = js.getCompletionsAtPosition('/block.js', doc.offsetAt({ line, character }), { includeCompletionsWithInsertText: false });
  if (!info) return [];
  return info.entries.map((e) => ({ label: e.name, kind: KINDS[e.kind] ?? 1, sortText: e.sortText, detail: e.kind }));
}

function jsHover({ text, line, character, names = [] }) {
  jsSetup(text, names);
  const doc = TextDocument.create('file:///block.js', 'javascript', 0, text);
  const at = doc.offsetAt({ line, character });
  const info = js.getQuickInfoAtPosition('/block.js', at);
  if (!info) return null;
  const sig = ts.displayPartsToString(info.displayParts);
  const docs = ts.displayPartsToString(info.documentation);
  return {
    contents: { kind: 'markdown', value: '```ts\n' + sig + '\n```' + (docs ? '\n\n' + docs : '') },
    range: { start: doc.positionAt(info.textSpan.start), end: doc.positionAt(info.textSpan.start + info.textSpan.length) },
  };
}

const htmlLs = html();
const cssLs = css();
const scssLs = scss();
const markdown = { documentation: ['markdown', 'plaintext'], contentFormat: ['markdown', 'plaintext'] };

function run({ op, text, line = 0, character = 0, names }) {
  const position = { line, character };
  switch (op) {
    case 'htmlComplete': {
      const doc = TextDocument.create('file:///v.html', 'html', 0, text);
      return htmlLs.doComplete(doc, position, htmlLs.parseHTMLDocument(doc)).items;
    }
    case 'htmlHover': {
      const doc = TextDocument.create('file:///v.html', 'html', 0, text);
      return htmlLs.doHover(doc, position, htmlLs.parseHTMLDocument(doc));
    }
    case 'cssComplete': {
      const doc = TextDocument.create('file:///v.css', 'css', 0, text);
      return cssLs.doComplete(doc, position, cssLs.parseStylesheet(doc)).items;
    }
    case 'cssHover': {
      const doc = TextDocument.create('file:///v.css', 'css', 0, text);
      return cssLs.doHover(doc, position, cssLs.parseStylesheet(doc));
    }
    case 'cssDiagnostics': {
      const doc = TextDocument.create('file:///v.css', 'css', 0, text);
      return cssLs.doValidation(doc, cssLs.parseStylesheet(doc));
    }
    case 'scssComplete': {
      const doc = TextDocument.create('file:///v.scss', 'scss', 0, text);
      return scssLs.doComplete(doc, position, scssLs.parseStylesheet(doc)).items;
    }
    case 'scssHover': {
      const doc = TextDocument.create('file:///v.scss', 'scss', 0, text);
      return scssLs.doHover(doc, position, scssLs.parseStylesheet(doc));
    }
    case 'scssDiagnostics': {
      const doc = TextDocument.create('file:///v.scss', 'scss', 0, text);
      return scssLs.doValidation(doc, scssLs.parseStylesheet(doc));
    }
    case 'jsComplete':
      return jsComplete({ text, line, character, names });
    case 'jsHover':
      return jsHover({ text, line, character, names });
    default:
      return null;
  }
}

cssLs.configure({ validate: true });
scssLs.configure({ validate: true });
createInterface({ input: process.stdin }).on('line', (l) => {
  let id = null;
  try {
    const req = JSON.parse(l);
    id = req.id;
    process.stdout.write(JSON.stringify({ id, result: run(req) ?? null }) + '\n');
  } catch (e) {
    process.stdout.write(JSON.stringify({ id, error: String(e) }) + '\n');
  }
});
