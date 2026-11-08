// Bundles template/app.ts into template/dist/app.js. `npm run build:template`.
import { build } from 'esbuild';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
const here = dirname(fileURLToPath(import.meta.url));
await build({
  entryPoints: [join(here, '..', 'template', 'app.ts')], bundle: true, format: 'esm', target: 'es2022',
  outfile: join(here, '..', 'template', 'dist', 'app.js'), logLevel: 'info',
});
