// Approve on a Nap Connect card counts only when it is the holder's click
// (NAP-4). The site places Nap's window and may focus it in the middle of a
// double click it asked for on its own page; that second click must not
// approve anything.
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { approveGuard, DRAW_MS, FOCUS_MS } from '../src/approve-guard.js';

function setup({ focused = true } = {}) {
  let t = 0, f = focused;
  const g = approveGuard({ now: () => t, focused: () => f });
  return { g, wait: (ms) => { t += ms; }, focus: () => { f = true; g.focus(); }, blur: () => { f = false; g.blur(); } };
}
const press = (g) => { g.down(); return g.click(); };

test('approve is ignored right after the window regains focus', () => {
  const { g, wait, focus, blur } = setup();
  g.drawn();
  wait(FOCUS_MS); g.move(); wait(10);
  assert.ok(g.ready(), 'armed while the holder is here');
  // The holder clicks back into the site; the site focuses Nap on the first
  // click of a double click and the second lands on Approve.
  blur(); wait(150); focus(); wait(80);
  g.move();
  assert.equal(press(g), false);
  assert.equal(g.ready(), false);
});

test('a press that began before the window was armed does not approve', () => {
  const { g, wait, focus, blur } = setup();
  g.drawn();
  blur(); wait(1000); focus();
  g.down(); // the press arrives with the focus
  wait(FOCUS_MS + 50); g.move();
  assert.equal(g.click(), false, 'judged by when the press came');
  assert.equal(press(g), true, 'a fresh press now is the holder\'s');
});

test('approve counts once the window has had focus a moment and the pointer moved in it', () => {
  const { g, wait } = setup();
  g.drawn();
  assert.equal(press(g), false, 'not on the frame the card is drawn');
  wait(DRAW_MS - 1); g.move();
  assert.equal(press(g), false);
  wait(FOCUS_MS);
  assert.equal(press(g), false, 'no pointer move since it gained focus');
  g.move();
  assert.equal(press(g), true);
});

test('a new card is not armed by the last one\'s readiness', () => {
  const { g, wait } = setup();
  g.drawn(); wait(FOCUS_MS); g.move();
  assert.ok(g.ready());
  g.drawn(); wait(100);
  assert.equal(press(g), false, 'a double click meant for the last card');
  wait(DRAW_MS);
  assert.equal(press(g), true);
});

test('a hidden or unfocused window never approves, by pointer or keyboard', () => {
  const { g, wait } = setup({ focused: false });
  g.drawn(); wait(5000); g.move();
  assert.equal(press(g), false);
  assert.equal(g.click({ keyboard: true }), false);
  assert.equal(g.wait(), null);
});

test('Enter or Space on Approve counts once the timing allows', () => {
  const { g, wait } = setup();
  g.drawn(); wait(100);
  assert.equal(g.click({ keyboard: true }), false);
  wait(FOCUS_MS);
  assert.equal(g.click({ keyboard: true }), true);
});

test('a tap counts on the timing alone: a finger does not hover first', () => {
  const { g, wait, focus, blur } = setup();
  g.drawn(); wait(FOCUS_MS);
  g.down({ pointerType: 'touch' });
  assert.equal(g.click(), true);
  blur(); wait(100); focus(); wait(100);
  g.down({ pointerType: 'touch' });
  assert.equal(g.click(), false, 'still not right after the window came back');
});
