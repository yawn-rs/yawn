// The TypeScript lib files the JavaScript helper needs, as one module: the bundled helper has no
// node_modules to read them from.
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';

const dir = dirname(createRequire(import.meta.url).resolve('typescript'));
const wanted = /^lib\.(es5|es201[5-9]|es202[0-2])(\..+)?\.d\.ts$|^lib\.dom(\.iterable)?\.d\.ts$|^lib\.decorators(\.legacy)?\.d\.ts$/;
const libs = {};
for (const name of readdirSync(dir).filter((n) => wanted.test(n))) libs[name] = readFileSync(join(dir, name), 'utf8');
writeFileSync(new URL('./libs.gen.mjs', import.meta.url), `export default ${JSON.stringify(libs)};\n`);
