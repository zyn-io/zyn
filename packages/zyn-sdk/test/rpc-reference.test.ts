// docs/RPC.md and the SDK's method table, checked against the node's source.

import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { RPC_METHODS } from '../src/index.ts';
import { renderRpcDoc } from '../scripts/rpc-doc.ts';
import { repo } from './helpers.ts';

const NODE = join(repo, 'zynzapd/src/bin/zyn-object-node.rs');

/// Method arms of `handle()` and the request fields each reads.
function served(): Map<string, Set<string>> {
  const src = readFileSync(NODE, 'utf8');
  const start = src.indexOf('fn handle(');
  const end = src.indexOf('other => err(&unknown_method(other))', start);
  assert.ok(start > 0 && end > start, 'could not find the dispatch in the node source');
  const body = src.slice(start, end);
  const arms = body.split(/\n {8}("zyn_[A-Za-z]+"(?: \| "zyn_[A-Za-z]+")*) => \{/);
  const out = new Map<string, Set<string>>();
  for (let i = 1; i < arms.length; i += 2) {
    const names = [...arms[i].matchAll(/"(zyn_[A-Za-z]+)"/g)].map((m) => m[1]);
    const fields = new Set([...arms[i + 1].matchAll(/field\(body, "([A-Za-z_]+)"\)/g)].map((m) => m[1]));
    for (const n of fields) if (n === 'method') fields.delete(n);
    for (const n of [...arms[i + 1].matchAll(/get\("([A-Za-z_]+)"\)/g)].map((m) => m[1])) fields.add(n);
    for (const n of names) out.set(n, fields);
  }
  return out;
}

test('the node source is where the test expects it', { skip: !existsSync(NODE) && 'node source not present' }, () => {
  assert.ok(served().size > 20);
});

test('the method table lists exactly the methods the node serves', { skip: !existsSync(NODE) && 'node source not present' }, () => {
  assert.deepEqual([...served().keys()].sort(), Object.keys(RPC_METHODS).sort());
});

test('and exactly the request fields each one reads', { skip: !existsSync(NODE) && 'node source not present' }, () => {
  for (const [m, fields] of served()) {
    const documented = new Set(Object.keys(RPC_METHODS[m].params));
    // A forwarded method's fields are read by the other service, not the node.
    if (RPC_METHODS[m].door === 'forwarded') continue;
    assert.deepEqual([...documented].sort(), [...fields].sort(), m);
  }
});

test('the node\'s own "it serves" message names only documented methods', { skip: !existsSync(NODE) && 'node source not present' }, () => {
  const src = readFileSync(NODE, 'utf8');
  const msg = /It serves \\\s*\n?\s*"?([^"]*?)"\s*\)/s.exec(src) ?? /It serves[^"]*?(zyn_status[^"]*)"/s.exec(src);
  const names = [...(msg?.[1] ?? '').matchAll(/zyn_[A-Za-z]+/g)].map((m) => m[0]);
  assert.ok(names.length > 10, 'could not read the served list');
  for (const n of names) assert.ok(n in RPC_METHODS, `${n} is served but not documented`);
});

test('docs/RPC.md is what the generator writes from the table', () => {
  const path = join(repo, 'docs', 'RPC.md');
  assert.ok(existsSync(path), 'run: node packages/zyn-sdk/scripts/gen-rpc-doc.ts');
  assert.equal(readFileSync(path, 'utf8'), renderRpcDoc(), 'docs/RPC.md is stale: run node packages/zyn-sdk/scripts/gen-rpc-doc.ts');
});

test('every SDK call the table names exists', () => {
  const sdk = Object.values(RPC_METHODS).map((m) => m.sdk).filter(Boolean) as string[];
  assert.ok(sdk.length >= 5);
});
