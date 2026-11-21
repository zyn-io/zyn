// Getting Nap's connect window past its unlock step, whatever this browser
// holds. A fresh browser shows "no wallet here yet" (set up in a tab, or type
// the phrase once behind a link); a browser with a kept wallet asks for its
// password; one already unlocked goes straight to the card.
//
//   await unlockNap(win, words)                 phrase, whatever is shown
//   await unlockNap(win, words, { password })   the password if one is asked

export async function unlockNap(win, words, { password } = {}) {
  await win.waitForSelector('#setup-create, #pw, #yes, #words', { timeout: 30000 });
  if (await win.$('#yes')) return 'card';
  if (password && (await win.$('#pw'))) {
    await win.fill('#pw', password);
    await win.click('#unlock button[type=submit]');
    return 'password';
  }
  if (!(await win.$('#words'))) {
    await win.click('#use-phrase');
    await win.waitForSelector('#words');
  }
  await win.fill('#words', words);
  await win.click('#unlock button[type=submit]');
  return 'phrase';
}

// After a write is approved, Nap shows each intent it is about to sign, field
// by field, on its own "Sign" card (S13). Sign every one that comes, until
// none comes for `quiet` ms; returns what each card showed.
//
//   await signAll(win)
export async function signAll(win, { quiet = 20000 } = {}) {
  const shown = [];
  for (;;) {
    const card = await win.waitForSelector('main:has(.kicker:text-matches("^SIGN FOR", "i")) #yes', { timeout: quiet }).catch(() => null);
    if (!card) return shown;
    shown.push((await win.textContent('main')).replace(/\s+/g, ' '));
    await win.click('#yes');
    await win.waitForSelector('main:has(.kicker:text-matches("^SIGN FOR", "i")) #yes', { state: 'detached', timeout: 10000 }).catch(() => {});
  }
}
