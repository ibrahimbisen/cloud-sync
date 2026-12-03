// Builds the Live Docs editor into App/Resources (flat: live-editor.{html,js,css}).
import * as esbuild from 'esbuild';
import { copyFileSync, statSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, '..', '..', 'App', 'Resources');

const js = await esbuild.build({
  entryPoints: [join(here, 'src/editor.js')],
  outfile: join(out, 'live-editor.js'),
  bundle: true,
  format: 'iife',
  platform: 'browser',
  target: ['safari15'],
  minify: true,
  sourcemap: false,
  legalComments: 'none',
  metafile: true,
  define: { 'process.env.NODE_ENV': '"production"' },
});

// Exactly one copy of yjs may be bundled, or y-prosemirror and our Y.Doc disagree.
const yjsCopies = new Set(
  Object.keys(js.metafile.inputs)
    .map(p => p.match(/^(.*node_modules\/yjs)\//))
    .filter(Boolean)
    .map(m => m[1]),
);
if (yjsCopies.size !== 1) {
  console.error('Expected exactly one yjs copy in bundle, found:', [...yjsCopies]);
  process.exit(1);
}

await esbuild.build({
  entryPoints: [join(here, 'src/editor.css')],
  outfile: join(out, 'live-editor.css'),
  bundle: true,
  minify: true,
  sourcemap: false,
  target: ['safari15'],
});

copyFileSync(join(here, 'src/live-editor.html'), join(out, 'live-editor.html'));

for (const f of ['live-editor.html', 'live-editor.js', 'live-editor.css']) {
  console.log(f.padEnd(18), (statSync(join(out, f)).size / 1024).toFixed(1), 'KB');
}
console.log('yjs:', [...yjsCopies][0]);
