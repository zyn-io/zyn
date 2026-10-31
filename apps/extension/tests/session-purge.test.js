import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

// NAP-10: the extension's background removes the unlocked wallet's keys when
// their idle deadline passes, instead of leaving them in session storage
// until something next reads them. Run against the source, with a fake
// chrome: no build needed.
function background(now) {
  const held = new Map();
  const alarms = new Map();
  const on = { changed: [], alarm: [] };
  const chrome = {
    storage: {
      session: {
        get: async (k) => (held.has(k) ? { [k]: held.get(k) } : {}),
        set: async (o) => { for (const [k, v] of Object.entries(o)) held.set(k, v); for (const f of on.changed) f(Object.fromEntries(Object.keys(o).map((k) => [k, {}])), 'session'); },
        remove: async (k) => { held.delete(k); for (const f of on.changed) f({ [k]: {} }, 'session'); },
      },
      onChanged: { addListener: (f) => on.changed.push(f) },
    },
    alarms: {
      create: async (name, o) => { alarms.set(name, o.when); },
      clear: async (name) => alarms.delete(name),
      onAlarm: { addListener: (f) => on.alarm.push(f) },
    },
    windows: { onRemoved: { addListener() {} } },
    runtime: { onMessage: { addListener() {} } },
  };
  const DateNow = { now: () => now.t };
  vm.runInNewContext(readFileSync(new URL('../src/background.js', import.meta.url), 'utf8'), { chrome, Date: DateNow });
  const ring = async (name) => { for (const f of on.alarm) f({ name }); await new Promise((r) => setTimeout(r, 5)); };
  return { held, alarms, chrome, ring };
}
const settle = () => new Promise((r) => setTimeout(r, 5));

test('the keys are removed when the idle deadline passes', async () => {
  const now = { t: 1_000_000 };
  const b = background(now);
  await b.chrome.storage.session.set({ 'nap.session': { keys: 'k', until: now.t + 900_000 } });
  await settle();
  assert.equal(b.alarms.get('nap.session.purge'), now.t + 901_000, 'an alarm at the deadline');
  // The holder acts: the deadline moves, and the alarm with it.
  now.t += 600_000;
  await b.chrome.storage.session.set({ 'nap.session': { keys: 'k', until: now.t + 900_000 } });
  await settle();
  assert.equal(b.alarms.get('nap.session.purge'), now.t + 901_000);
  // An alarm that rings early (the old one) removes nothing.
  await b.ring('nap.session.purge');
  assert.ok(b.held.has('nap.session'));
  now.t += 901_000;
  await b.ring('nap.session.purge');
  assert.equal(b.held.has('nap.session'), false, 'gone, not just refused');
  assert.equal(b.alarms.has('nap.session.purge'), false);
});

test('keys that lapsed while the worker was stopped are cleared when it next runs', async () => {
  const now = { t: 5_000_000 };
  const b = background(now);
  // Put there with no change event, as if before this worker started.
  b.held.set('nap.session', { keys: 'k', until: now.t - 1 });
  await b.ring('nap.session.purge');
  assert.equal(b.held.has('nap.session'), false);
});
