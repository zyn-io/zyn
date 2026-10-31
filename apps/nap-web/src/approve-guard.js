// When an Approve click is the holder's (NAP-4).
//
// A site opens Nap's window where it likes and may call `focus()` on it in the
// middle of a double click it asked for on its own page. If Approve were
// armed whenever the card had been up long enough, the second click would land
// on it. So a click counts only when this window has had focus for a moment
// and the pointer has moved inside it since — and the press that started the
// click came after that, not before the window jumped in front.
//
// No DOM here, so the rule can be tested with a clock: connect-app.js feeds it
// the window's events.

export const DRAW_MS = 500;
export const FOCUS_MS = 600;

export function approveGuard({ now = () => performance.now(), focused = () => true } = {}) {
  let drawnAt = -Infinity;
  let focusAt = focused() ? now() : null;
  let moved = false;
  let downOk = false;
  let touch = false;

  const timed = () => focusAt !== null && focused() && now() - focusAt >= FOCUS_MS && now() - drawnAt >= DRAW_MS;
  const ready = () => timed() && moved;

  return {
    /// A new card is up: nothing on it counts for a moment.
    drawn() { drawnAt = now(); downOk = false; },
    /// The window lost focus or was hidden: whatever comes next is suspect.
    blur() { focusAt = null; moved = false; downOk = false; },
    focus() { if (focusAt === null) { focusAt = now(); moved = false; downOk = false; } },
    /// The pointer moved inside this window. Before the focus delay has run
    /// it does not count: the jump in front and the move can be one gesture.
    move() { if (focusAt !== null && now() - focusAt >= FOCUS_MS) moved = true; },
    /// A press began. Remembered, because the click it ends in is judged by
    /// when the press came, not when the button was let go. A touch or a pen
    /// has no pointer hovering before it: the press itself is the hand on
    /// this window, so only the timing applies.
    down({ pointerType = 'mouse' } = {}) { touch = pointerType !== 'mouse'; downOk = touch ? timed() : ready(); },
    ready,
    /// How long until the timing alone would allow a click, if focused.
    wait: () => (focusAt === null ? null : Math.max(0, focusAt + FOCUS_MS - now(), drawnAt + DRAW_MS - now())),
    /// Whether this click is the holder's. `keyboard` is a click the browser
    /// made from Enter or Space on the focused button: no pointer, so only
    /// the timing applies.
    click({ keyboard = false } = {}) {
      const ok = keyboard || touch ? timed() && (keyboard || downOk) : downOk && ready();
      downOk = false;
      return ok;
    },
  };
}
