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

// Nap's modules are imported by relative path (../../nap-web/src/...), so Vite and
// `node --test` resolve them the same way; no alias.
export default defineConfig({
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
