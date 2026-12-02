'use strict';
/**
 * previewer: ask the running Glimpse / Quick Look previewer to show a file.
 *
 *   const previewer = require('previewer');
 *   await previewer.open('C:/Users/User/Documents/example.pdf');
 *
 * Works in Node.js and Electron (main process). It speaks the app's protocol directly (see doc.md): newline-delimited
 * JSON over a loopback TCP socket, found through the endpoint file. If the app is not running it is started and the
 * request is sent as soon as it is ready. No dependencies.
 */

const net = require('net');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const { fileURLToPath } = require('url');

const PROTOCOL_VERSION = 1;
const MAX_LINE = 64 * 1024;

/**
 * Every failure is a PreviewerError. `err.code` is one of:
 *   invalid_path, not_found, unreadable, not_running, start_failed, timeout, connection, protocol,
 *   unauthorized, unsupported_version, bad_request, busy, internal
 */
class PreviewerError extends Error {
  constructor(code, message, details) {
    super(message);
    this.name = 'PreviewerError';
    this.code = code;
    if (details && details.path !== undefined) this.path = details.path;
    if (details && details.cause !== undefined) this.cause = details.cause;
  }
}

// ------------------------------------------------------------------------------------------------ endpoint

function endpointFile() {
  if (process.env.PREVIEWER_ENDPOINT) return process.env.PREVIEWER_ENDPOINT;
  let base;
  if (process.platform === 'win32') {
    base = process.env.APPDATA;
  } else {
    base = process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config');
  }
  if (!base) return null;
  return path.join(base, 'quicklook-rs', 'ipc.json');
}

/** The parsed endpoint file, or null when there is none / it is unreadable. */
function readEndpoint() {
  const file = endpointFile();
  if (!file) return null;
  try {
    const ep = JSON.parse(fs.readFileSync(file, 'utf8'));
    if (!ep || typeof ep.port !== 'number') return null;
    return ep;
  } catch (_) {
    return null;
  }
}

// ------------------------------------------------------------------------------------------------ paths

/** Check the argument and return the absolute path to send. Mirrors the checks of the Rust client. */
function preparePath(input) {
  let p = input;
  if (p instanceof URL) p = fileURLToPath(p);
  if (typeof p !== 'string') {
    throw new PreviewerError('invalid_path', 'the path must be a string (or a file: URL)');
  }
  if (p.trim() === '') throw new PreviewerError('invalid_path', 'the path is empty');
  if (p.includes('\0')) throw new PreviewerError('invalid_path', 'the path contains a NUL character');
  if (/^file:/i.test(p)) {
    try {
      p = fileURLToPath(p);
    } catch (e) {
      throw new PreviewerError('invalid_path', 'not a valid file:// URI', { cause: e });
    }
  }
  p = path.resolve(p); // relative paths are taken from this process's folder
  let st;
  try {
    st = fs.statSync(p);
  } catch (e) {
    if (e.code === 'ENOENT' || e.code === 'ENOTDIR') {
      throw new PreviewerError('not_found', `no such file or folder: ${p}`, { path: p });
    }
    throw new PreviewerError('unreadable', `can't read ${p}: ${e.message}`, { path: p, cause: e });
  }
  if (!st.isFile() && !st.isDirectory()) {
    throw new PreviewerError('invalid_path', 'not a regular file or folder', { path: p });
  }
  return p;
}

// ------------------------------------------------------------------------------------------------ talking

let nextId = 1;

/** One request / one answer. Rejects with not_running when nobody is listening. */
function tryExchange(command, sentPath, ioTimeout) {
  return new Promise((resolve, reject) => {
    const ep = readEndpoint();
    if (!ep || !ep.port) return reject(new PreviewerError('not_running', 'the previewer is not running'));
    const id = `${process.pid}-${nextId++}`;
    const request = Object.assign({ v: PROTOCOL_VERSION, id, token: ep.token || '' }, command);
    const socket = net.connect({ host: '127.0.0.1', port: ep.port });
    let buffer = '';
    let done = false;
    const finish = (err, value) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      socket.destroy();
      err ? reject(err) : resolve(value);
    };
    const timer = setTimeout(
      () => finish(new PreviewerError('timeout', 'the previewer did not answer in time')),
      ioTimeout
    );
    socket.setEncoding('utf8');
    socket.on('connect', () => socket.write(JSON.stringify(request) + '\n'));
    socket.on('data', (chunk) => {
      buffer += chunk;
      const end = buffer.indexOf('\n');
      if (end < 0) {
        if (buffer.length > MAX_LINE) finish(new PreviewerError('protocol', 'the answer is too long'));
        return;
      }
      let answer;
      try {
        answer = JSON.parse(buffer.slice(0, end));
      } catch (e) {
        return finish(new PreviewerError('protocol', 'the previewer sent something that is not JSON', { cause: e }));
      }
      if (answer && answer.ok === true) {
        return finish(null, { app: answer.app, pid: answer.pid });
      }
      const e = (answer && answer.error) || {};
      const code = typeof e.code === 'string' ? e.code : 'internal';
      finish(new PreviewerError(code, e.message || 'the previewer refused the request', { path: sentPath }));
    });
    socket.on('error', (e) => {
      // Nobody listens on the port any more: the endpoint file is left over from an app that is gone.
      if (e.code === 'ECONNREFUSED' || e.code === 'ECONNRESET' && !buffer) {
        return finish(new PreviewerError('not_running', 'the previewer is not running', { cause: e }));
      }
      finish(new PreviewerError('connection', `couldn't talk to the previewer: ${e.message}`, { cause: e }));
    });
    socket.on('close', () => {
      if (!done) finish(new PreviewerError('protocol', 'the connection closed without an answer'));
    });
  });
}

// ------------------------------------------------------------------------------------------------ starting the app

function exeName() {
  return process.platform === 'win32' ? 'quicklook.exe' : 'quicklook';
}

function isFile(p) {
  try {
    return fs.statSync(p).isFile();
  } catch (_) {
    return false;
  }
}

function findExe(options) {
  if (options.exe) return options.exe;
  if (process.env.PREVIEWER_EXE) return process.env.PREVIEWER_EXE;
  const ep = readEndpoint();
  if (ep && ep.exe && isFile(ep.exe)) return ep.exe; // where the app lived the last time it ran
  const dirs = (process.env.PATH || '').split(path.delimiter).filter(Boolean);
  for (const dir of dirs) {
    const candidate = path.join(dir, exeName());
    if (isFile(candidate)) return candidate;
  }
  return null;
}

/** Start the app detached. Resolves with a handle that says whether the process has already ended. */
function startApp(options) {
  const exe = findExe(options);
  if (!exe) {
    throw new PreviewerError(
      'start_failed',
      "can't find the previewer program: put it on the PATH, or set PREVIEWER_EXE (or the `exe` option)"
    );
  }
  const state = { exited: false, exitedAt: 0, error: null };
  let child;
  try {
    child = spawn(exe, ['--tray'], { detached: true, stdio: 'ignore', windowsHide: true });
  } catch (e) {
    throw new PreviewerError('start_failed', `couldn't start ${exe}: ${e.message}`, { cause: e });
  }
  child.on('error', (e) => {
    state.error = e;
  });
  child.on('exit', () => {
    state.exited = true;
    state.exitedAt = Date.now();
  });
  child.unref();
  return { state, exe };
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function exchange(command, options, sentPath) {
  const opts = Object.assign({ startIfNeeded: true, timeout: 10000 }, options);
  try {
    return await tryExchange(command, sentPath, opts.timeout);
  } catch (e) {
    if (!(e instanceof PreviewerError) || e.code !== 'not_running' || !opts.startIfNeeded) throw e;
  }
  const started = startApp(opts);
  const deadline = Date.now() + opts.timeout;
  for (;;) {
    try {
      return await tryExchange(command, sentPath, opts.timeout);
    } catch (e) {
      if (!(e instanceof PreviewerError) || e.code !== 'not_running') throw e;
    }
    if (started.state.error) {
      throw new PreviewerError('start_failed', `couldn't start ${started.exe}: ${started.state.error.message}`, {
        cause: started.state.error,
      });
    }
    // The process we started may end at once because another copy won the race to be the only instance.
    if (started.state.exited && Date.now() - started.state.exitedAt > 3000) {
      throw new PreviewerError('start_failed', 'the app started and quit again without listening');
    }
    if (Date.now() >= deadline) throw new PreviewerError('timeout', 'the previewer did not start in time');
    await sleep(100);
  }
}

// ------------------------------------------------------------------------------------------------ public API

/**
 * Show a file or folder. Starts the app if needed.
 * @param {string|URL} filePath absolute or relative path (spaces / Unicode are fine), or a file: URL
 * @param {{newWindow?: boolean, pin?: boolean, startIfNeeded?: boolean, timeout?: number, exe?: string}} [options]
 * @returns {Promise<{app: string, pid: number}>}
 */
async function open(filePath, options = {}) {
  const abs = preparePath(filePath);
  const command = { cmd: 'open', path: abs, new_window: !!options.newWindow, pin: !!options.pin };
  return exchange(command, options, abs);
}

/** Is the app running? Resolves with its version and pid, rejects with `not_running`. Never starts it. */
function ping() {
  return exchange({ cmd: 'ping' }, { startIfNeeded: false }, undefined);
}

/** Close the current preview (unless the user pinned it). Never starts the app. */
async function close() {
  await exchange({ cmd: 'close' }, { startIfNeeded: false }, undefined);
}

module.exports = { open, ping, close, PreviewerError, endpointFile };
