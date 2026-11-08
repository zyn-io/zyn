import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { here, repo } from './helpers.ts';

const tpl = join(here, '..', 'template');

test('the template page has every element the script drives', () => {
  const html = readFileSync(join(tpl, 'index.html'), 'utf8');
  const app = readFileSync(join(tpl, 'app.ts'), 'utf8');
  const ids = new Set([...app.matchAll(/\$(?:<[^>]+>)?\('([a-z]+)'\)/g)].map((m) => m[1]));
  assert.ok(ids.size >= 8);
  for (const id of ids) assert.ok(html.includes(`id="${id}"`), `index.html has no #${id}`);
});

test('the template\'s Nap Connect is a verbatim copy, as that file asks', () => {
  assert.equal(readFileSync(join(tpl, 'nap-connect.js'), 'utf8'), readFileSync(join(repo, 'apps/nap-connect/nap-connect.js'), 'utf8'));
});

test('docs do not claim what DECISIONS 103.5 forbids', () => {
  for (const f of ['docs/BUILDING-APPS.md', 'docs/RPC.md', 'packages/zyn-sdk/src/nap.ts']) {
    const t = readFileSync(join(repo, f), 'utf8');
    assert.ok(!/permissionless application platform|Zcash smart contracts?\b(?!\.)/i.test(t.replace(/not as Zcash smart contracts/g, '')), f);
    assert.ok(!/anyone can deploy/i.test(t.replace(/not as a platform anyone can deploy to/g, '')), f);
  }
});
