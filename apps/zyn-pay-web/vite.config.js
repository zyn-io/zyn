import { defineConfig } from 'vite';
import { resolve } from 'node:path';

// The pages call /rpc/testnet. On Cloudflare Pages functions/rpc/[[path]].js relays it;
// locally ZYN_RPC_URL does the same: /rpc/testnet -> <url>/object and nothing else
// (the function's ROUTES table: testnet only).
const upstream = process.env.ZYN_RPC_URL;
const proxy = upstream
  ? {
      '^/rpc/testnet$': {
        target: upstream.replace(/\/$/, ''),
        changeOrigin: true,
        rewrite: () => '/object',
      },
    }
  : undefined;

// Nap's modules are imported by relative path (../../nap-web/src/...). The
// packages they import by name resolve as if imported from here: from this
// app's node_modules, pinned in its own lockfile, never from
// apps/nap-web/node_modules. So `npm ci` here is a whole build.
// tests/resolve.mjs does the same for `node --test`.
const napSrc = resolve(__dirname, '../nap-web/src');
const napDepsFromHere = {
  name: 'nap-deps-from-here',
  enforce: 'pre',
  resolveId(source, importer, options) {
    if (!importer?.startsWith(napSrc) || !/^[@a-z]/i.test(source)) return null;
    return this.resolve(source, resolve(__dirname, 'index.html'), { ...options, skipSelf: true });
  },
};

export default defineConfig({
  plugins: [napDepsFromHere],
  server: { fs: { allow: ['..'] }, proxy },
  preview: { proxy },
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
