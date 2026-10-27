// Nap's modules (../../nap-web/src/...) import @noble/* and @scure/bip39 by
// name. Node would look for them in apps/nap-web/node_modules; this sends
// those lookups here instead, so the tests use this app's pinned copies, as
// the build does (vite.config.js `napDepsFromHere`).
// module.registerHooks needs Node 22.15+ or 23.5+ (package.json `engines`).
import { registerHooks } from 'node:module';

const here = new URL('../package.json', import.meta.url).href;
const bare = (s) => !s.startsWith('.') && !s.startsWith('/') && !/^[a-z]+:/.test(s);

registerHooks({
  resolve(specifier, context, next) {
    if (bare(specifier) && context.parentURL?.includes('/nap-web/src/')) return next(specifier, { ...context, parentURL: here });
    return next(specifier, context);
  },
});
