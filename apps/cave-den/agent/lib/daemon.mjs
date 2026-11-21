// The agent's background process and the way the commands reach it: one JSON
// request a line over a Unix socket in the agent's folder, one JSON answer a
// line back (or, for watch, a line per message until the command goes).
// Only this process touches the agent's MLS state.
import { spawn } from 'node:child_process';
import { createHash, createHmac, randomBytes, timingSafeEqual } from 'node:crypto';
import { createWriteStream, lstatSync, mkdirSync, readFileSync } from 'node:fs';
import { link, mkdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { connect, createServer } from 'node:net';
import { tmpdir, userInfo } from 'node:os';
import { join } from 'node:path';
import { Agent } from './agent.mjs';

/// The socket's path: in the agent's folder, or, where that path is too long
/// for a socket, in a folder of this user's own (XDG_RUNTIME_DIR, or one made
/// 0700 in the temporary folder and checked to be theirs) under a hash of it.
export function socketPath(dir, platform = process.platform) {
  // Windows: a named pipe, named for this user and folder.
  if (platform === 'win32') return `\\\\.\\pipe\\epeaky-agent-${createHash('sha256').update(`${userInfo().username}|${dir.toLowerCase()}`).digest('hex').slice(0, 24)}`;
  const p = join(dir, 'agent.sock');
  if (p.length < 100) return p;
  const uid = process.getuid?.() ?? 0;
  const base = process.env.XDG_RUNTIME_DIR || join(tmpdir(), `epeaky-agent-${uid}`);
  try { mkdirSync(base, { recursive: true, mode: 0o700 }); } catch { /* there */ }
  const st = lstatSync(base);
  if (!st.isDirectory() || st.uid !== uid || (st.mode & 0o077)) throw new Error(`${base} is not a folder of this user's alone; set XDG_RUNTIME_DIR, or give the agent a shorter folder`);
  return join(base, `${createHash('sha256').update(dir).digest('hex').slice(0, 16)}.sock`);
}

/// The agent's own secret, in its folder (made once). The background process
/// answers each command with proof that it holds it, so nothing else that
/// listens on the agent's socket or pipe (another user, on Windows) can pass
/// for it.
export async function secretOf(dir) {
  const file = join(dir, 'agent.secret');
  try { return (await readFile(file, 'utf8')).trim(); } catch (e) { if (e.code !== 'ENOENT') throw e; }
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const s = randomBytes(32).toString('hex');
  try { await writeFile(file, s, { mode: 0o600, flag: 'wx' }); } catch (e) { if (e.code !== 'EEXIST') throw e; }
  return (await readFile(file, 'utf8')).trim();
}
/// This package's version: the background process says it with its proof,
/// so a command of another version stops before it asks for what that
/// process does not know.
export const VERSION = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')).version;
export const proofFor = (secret, nonce) => createHmac('sha256', secret).update(`epeaky-agent|${nonce}`).digest('hex');

/// One process per agent: a lock file named for it, made only if there is
/// none (link fails if it exists), and taken over only from a process that
/// is gone.
export async function lock(dir) {
  const file = join(dir, 'agent.lock');
  const mine = `${file}.${process.pid}`;
  await writeFile(mine, String(process.pid), { mode: 0o600 });
  try {
    for (let tries = 0; tries < 2; tries++) {
      try { await link(mine, file); return () => rm(file, { force: true }); } catch (e) { if (e.code !== 'EEXIST') throw e; }
      const pid = Number(await readFile(file, 'utf8').catch(() => '0'));
      let living = false;
      try { process.kill(pid, 0); living = pid > 0; } catch (e) { living = e.code === 'EPERM'; }
      if (living) throw new Error('This agent is already running.');
      await rm(file, { force: true });
    }
    throw new Error('This agent is already running.');
  } finally {
    await rm(mine, { force: true });
  }
}

/// Run the agent here, in the foreground, until told to stop.
export async function serve(dir) {
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const path = socketPath(dir);
  const unlock = await lock(dir);
  if (process.platform !== 'win32') await rm(path, { force: true });
  const logFile = createWriteStream(join(dir, 'agent.log'), { flags: 'a', mode: 0o600 });
  const log = (t) => logFile.write(`${new Date().toISOString()} ${t}\n`);
  const agent = new Agent(dir, log);
  try { await agent.run(); } catch (e) { log(`could not start: ${e.message}`); await new Promise((r) => logFile.end(r)); await unlock(); throw e; }
  log(`up as ${agent.me.name}`);
  const secret = await secretOf(dir);
  const server = createServer((sock) => talk(agent, sock, () => stop(), secret));
  // The socket is this user's alone, wherever it lies.
  process.umask(0o077);
  await new Promise((resolve, reject) => { server.once('error', reject); server.listen(path, resolve); });
  let stopping = false;
  async function stop() {
    if (stopping) return;
    stopping = true;
    log('down');
    server.close();
    await agent.den.save().catch(() => {});
    if (process.platform !== 'win32') await rm(path, { force: true });
    await unlock();
    process.exit(0);
  }
  process.on('SIGTERM', stop);
  process.on('SIGINT', stop);
  // In again, as at the start of a day (a new session if this one is ending).
  process.on('SIGHUP', () => agent.newDay());
  return agent;
}

/// One connection: the command's nonce first, answered with the proof that
/// this is the agent's own process, and only then the command, so whatever
/// else might listen on the socket or pipe never hears it. (A request of
/// 0.5 or older sends both on one line.)
export function talk(agent, sock, stop, secret) {
  let buf = '';
  let proof = null;
  let busy = false;
  // A reader that falls far behind is let go rather than held in memory. The
  // first answer carries the proof.
  const send = (o) => {
    if (sock.destroyed) return;
    if (proof) { o = { ...o, proof, version: VERSION }; proof = null; }
    sock.write(`${JSON.stringify(o)}\n`);
    if (sock.writableLength > 4 << 20) sock.destroy();
  };
  sock.on('error', () => {});
  sock.on('data', async (chunk) => {
    if (busy) return sock.destroy();
    buf += chunk;
    if (buf.length > 1 << 20) return sock.destroy();
    const nl = buf.indexOf('\n');
    if (nl < 0) return;
    const line = buf.slice(0, nl);
    buf = buf.slice(nl + 1);
    let req;
    try { req = JSON.parse(line); } catch { send({ ok: false, error: 'not a request' }); return sock.end(); }
    if (typeof req?.nonce === 'string' && /^[0-9a-f]{32}$/.test(req.nonce)) proof = proofFor(secret, req.nonce);
    if (req?.hello) { send({ ok: true, data: 'hello' }); return; }
    busy = true;
    try {
      if (req.cmd === 'watch') return watch(agent, sock, req.args || {}, send);
      send({ ok: true, data: await answer(agent, req.cmd, req.args || {}) });
      sock.end();
      if (req.cmd === 'down') setTimeout(stop, 50);
    } catch (e) {
      send({ ok: false, error: e.message, code: e.code || null });
      sock.end();
    }
  });
}

async function answer(agent, cmd, a) {
  if (cmd !== 'status' && cmd !== 'down') await agent.settled();
  switch (cmd) {
    case 'status': return agent.status();
    case 'rooms': return agent.rooms();
    case 'read': return agent.read(a.room, a);
    case 'send': return agent.send(a.room, a.text, a.reply, a.for ?? null);
    case 'search': return agent.search(a.q);
    case 'next': return agent.next(a);
    case 'pins': return agent.pins(a.room);
    case 'rules': return agent.rulesNow();
    case 'tasks': return agent.tasks(a);
    case 'task': return a.new ? agent.newTask(a.room, a.to, a.text, a.reply, a.for ?? null) : agent.taskState(a.id, a.state, a.text || '', a.artifacts || []);
    case 'log': return agent.journalOf(a);
    case 'notes': return agent.notes(a);
    case 'note': return agent.note(a.q);
    case 'note-write': return agent.noteWrite(a);
    case 'note-edit': return agent.noteEdit(a);
    case 'note-search': return agent.noteSearch(a.q);
    case 'backlog': return agent.backlog(a);
    case 'tick': return agent.check(a.q, a.n, !!a.done);
    case 'owner':
      if (a.clear) { await agent.clearOwner(); return null; }
      if (a.code) return agent.own(a.code, Number.isFinite(a.wait) ? Math.min(600, Math.max(1, a.wait)) * 1000 : undefined);
      return agent.ownerOf();
    case 'down': return null;
    default: throw new Error(`no command ${cmd}`);
  }
}

/// New messages as they arrive, each a line, until the command goes; with
/// once, only the first that matches.
async function watch(agent, sock, a, send) {
  await agent.settled();
  const room = a.room ? agent.room(a.room).id : null;
  send({ ok: true, data: 'watching' });
  const f = (r) => {
    if (room && r.room !== room) return;
    if (a.mentions && !r.mention) return;
    if (a.orders && r.authority !== 'owner' && r.authority !== 'delegated') return;
    agent.handedOrders([r]).catch(() => {});
    send({ message: r });
    if (a.once) { agent.listeners.delete(f); sock.end(); }
  };
  agent.listeners.add(f);
  sock.on('close', () => agent.listeners.delete(f));
}

export async function alive(path) {
  return new Promise((resolve) => {
    const s = connect(path);
    s.once('connect', () => { s.end(); resolve(true); });
    s.once('error', () => resolve(false));
  });
}

/// The background process for `dir`, started if it is not running.
export async function ensure(dir, bin) {
  const path = socketPath(dir);
  if (await alive(path)) return path;
  try { await stat(join(dir, 'agent.json')); } catch { throw Object.assign(new Error('No agent here yet: epeaky-agent join <invite link>'), { code: 'none' }); }
  const child = spawn(process.execPath, [bin, 'up', '--dir', dir], { detached: true, stdio: 'ignore', env: process.env, windowsHide: true });
  child.unref();
  const end = Date.now() + 30_000;
  while (Date.now() < end) {
    await new Promise((r) => setTimeout(r, 150));
    if (await alive(path)) return path;
    if (child.exitCode !== null) break;
  }
  throw Object.assign(new Error(`The agent's background process did not start; see ${join(dir, 'agent.log')}`), { code: 'start' });
}

/// One request to the background process: its answer, or, for watch, each
/// line to `each` until the process or the caller ends it. The command is
/// sent only once the process has proved it holds the agent's secret.
export function request(path, cmd, args, each = null, secret = null, version = null) {
  return new Promise((resolve, reject) => {
    const s = connect(path);
    const nonce = randomBytes(16).toString('hex');
    let buf = '';
    let stage = 'hello';
    s.on('connect', () => s.write(`${JSON.stringify({ hello: true, nonce })}\n`));
    s.on('data', (chunk) => {
      buf += chunk;
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        let o;
        try { o = JSON.parse(buf.slice(0, nl)); } catch { o = null; }
        buf = buf.slice(nl + 1);
        if (stage === 'hello') {
          // Only the agent's own process knows its secret; with none to
          // check by, nothing is sent.
          const want = secret && Buffer.from(proofFor(secret, nonce));
          if (!o || !secret || !(typeof o.proof === 'string' && o.proof.length === want.length && timingSafeEqual(Buffer.from(o.proof), want))) {
            s.destroy();
            return reject(Object.assign(new Error("Something other than this agent's background process answered on its socket. Stop it, and check who else can run programs on this machine."), { code: 'impostor' }));
          }
          if (version && o.version !== version) {
            s.destroy();
            // An older process (it took the command with its nonce) may still be stopped.
            if (cmd === 'down') return resolve(legacyDown(path));
            return reject(Object.assign(new Error(`This agent's background process runs epeaky-agent ${o.version || 'older than 0.3'}; this command is ${version}. Keep one version: run \`epeaky-agent down --agent …\` with either, then the command again with the one you keep.`), { code: 'version' }));
          }
          stage = 'answer';
          s.write(`${JSON.stringify({ cmd, args })}\n`);
        } else if (stage === 'answer') {
          stage = 'more';
          if (!o) { s.destroy(); return reject(new Error('The background process sent something unreadable.')); }
          if (!o.ok) return reject(Object.assign(new Error(o.error), { code: o.code }));
          if (!each) return resolve(o.data);
        } else if (each && o?.message) each(o.message);
      }
    });
    s.on('error', reject);
    s.on('close', () => resolve(null));
  });
}

// `down` to a process of 0.5 or older, which takes the command on the line it
// proves on: the command carries nothing.
function legacyDown(path) {
  return new Promise((resolve) => {
    const s = connect(path);
    s.on('connect', () => s.write(`${JSON.stringify({ cmd: 'down', args: {}, nonce: randomBytes(16).toString('hex') })}\n`));
    s.on('data', () => {});
    s.on('error', () => resolve(null));
    s.on('close', () => resolve(null));
  });
}
