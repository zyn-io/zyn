import { defineConfig } from 'vite';
import { resolve } from 'node:path';

// Nap's modules are imported by relative path (../../nap-web/src/...), so Vite and
// `node --test` resolve them the same way; no alias.
export default defineConfig({
  server: { fs: { allow: ['..'] } },
  build: {
    target: 'es2022',
    rollupOptions: {
      input: {
        index: resolve(__dirname, 'index.html'),
        lock: resolve(__dirname, 'lock.html'),
        vesting: resolve(__dirname, 'vesting.html'),
        view: resolve(__dirname, 'view.html'),
      },
    },
  },
});
