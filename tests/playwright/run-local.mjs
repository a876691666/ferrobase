#!/usr/bin/env node
/**
 * Starts a freshly built Ferrobase server in a unique temporary data directory
 * on a free loopback port, creates the superuser the suite logs in with, runs
 * the Playwright suite against it, and tears everything down again.
 *
 * Usage:
 *   node run-local.mjs                 # build, start server, run all tests
 *   node run-local.mjs admin-records   # pass a file/filter through to `playwright test`
 *   KEEP=1 node run-local.mjs          # keep the temp data dir and server log
 *
 * Environment:
 *   FERROBASE_BIN              Existing ferrobase binary (default: target/debug/ferrobase)
 *   CHROMIUM_PATH              Chrome/Chrome-for-Testing binary (auto-detected on macOS)
 *   FERROBASE_SUPERUSER_EMAIL  Superuser identity (default: ui@example.com)
 *   FERROBASE_SUPERUSER_PASSWORD
 *   KEEP                       1 keeps the temp dir after the run
 *
 * The script never starts another npm install and never downloads a browser;
 * run `npm install` once in this directory first.
 *
 * Node.js port of the former `run-local.sh`; the command sequence, environment
 * variables, messages and exit codes are unchanged. `set -euo pipefail` is
 * emulated by throwing `ScriptExit` with the failing command's status, which
 * ends up in `cleanup()` just like the shell `EXIT` trap.
 */

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

const here = import.meta.dirname;
const repo = path.resolve(here, '..', '..');
const bin = process.env.FERROBASE_BIN || path.join(repo, 'target/debug/ferrobase');
const keep = process.env.KEEP || '0';

const superuserEmail = process.env.FERROBASE_SUPERUSER_EMAIL || 'ui@example.com';
const superuserPassword = process.env.FERROBASE_SUPERUSER_PASSWORD || 'ui-pass-123';

/** Thrown when a child command failed; carries the status the script exits with. */
class ScriptExit extends Error {
  constructor(code) {
    super(`command exited with status ${code}`);
    this.code = code;
  }
}

let dataDir = '';
let serverLog = '';
let serverPid = 0;
let serverExited = null;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function isAlive(pid) {
  if (!pid) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** Exit status of a finished child, matching the shell's 128+signal convention. */
function exitStatusOf(result) {
  if (typeof result.status === 'number') return result.status;
  if (result.signal) return 128 + (os.constants.signals[result.signal] ?? 0);
  return 1;
}

/**
 * Runs a command to completion with inherited stdio; a non-zero status aborts
 * the script (`set -e`) and a missing executable maps to the shell's 127.
 */
function run(cmd, args, options = {}) {
  const result = spawnSync(cmd, args, { stdio: 'inherit', ...options });
  if (result.error) {
    const reason = result.error.code === 'ENOENT' ? 'command not found' : result.error.message;
    process.stderr.write(`${cmd}: ${reason}\n`);
    throw new ScriptExit(127);
  }
  if (exitStatusOf(result) !== 0) throw new ScriptExit(exitStatusOf(result));
  return result;
}

/** Binds an ephemeral loopback port, then releases it (as the old heredoc did). */
function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

/** Equivalent of `curl -fsS http://127.0.0.1:<port>/api/health`. */
function healthOk(port) {
  return new Promise((resolve) => {
    const request = http.get(
      { host: '127.0.0.1', port, path: '/api/health', timeout: 2000 },
      (response) => {
        response.resume();
        response.on('end', () => resolve(response.statusCode >= 200 && response.statusCode < 400));
      },
    );
    request.on('timeout', () => request.destroy(new Error('timeout')));
    request.on('error', () => resolve(false));
  });
}

/**
 * First regular file named `Google Chrome for Testing` under a `chrome-mac`
 * directory in the Playwright cache, mirroring
 *   find "$HOME/Library/Caches/ms-playwright" -maxdepth 6 -type f \
 *     -path '*chrome-mac*' -name 'Google Chrome for Testing' | head -1
 * Directory entries are sorted so repeated runs pick the same candidate.
 */
function findCachedChromium() {
  const root = path.join(os.homedir(), 'Library/Caches/ms-playwright');
  const target = 'Google Chrome for Testing';
  const walk = (dir, depth) => {
    // `find -maxdepth 6`: children of a directory at depth 6 are out of range.
    if (depth >= 6) return '';
    let entries;
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return '';
    }
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const entry of entries) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        const hit = walk(full, depth + 1);
        if (hit) return hit;
      } else if (entry.isFile() && entry.name === target && full.includes('chrome-mac')) {
        return full;
      }
    }
    return '';
  };
  return walk(root, 0);
}

/** Signals the background server and waits for it, like `kill` + `wait`. */
async function stopServer() {
  const pid = serverPid;
  serverPid = 0;
  if (!pid || !isAlive(pid)) return;
  try {
    process.kill(pid, 'SIGTERM');
  } catch {
    return;
  }
  // The shell's `wait` had no timeout; bound it so a wedged server cannot hang
  // teardown forever, then fall back to SIGKILL.
  await Promise.race([serverExited ?? sleep(0), sleep(5000)]);
  if (isAlive(pid)) {
    try {
      process.kill(pid, 'SIGKILL');
    } catch {
      // Already gone.
    }
  }
}

let cleaningUp = false;

/** Port of the shell `cleanup` trap: stop the server, then keep or drop the data dir. */
async function cleanup(status) {
  if (cleaningUp) return;
  cleaningUp = true;
  process.removeAllListeners('SIGINT');
  process.removeAllListeners('SIGTERM');
  await stopServer();
  if (keep === '1') {
    process.stderr.write(`kept data dir: ${dataDir}\n`);
  } else if (dataDir) {
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
  process.exit(status);
}

async function main() {
  const playwright = path.join(here, 'node_modules/@playwright/test');
  let hasPlaywright = false;
  try {
    hasPlaywright = fs.statSync(playwright).isDirectory();
  } catch {
    hasPlaywright = false;
  }
  if (!hasPlaywright) {
    process.stderr.write(
      `error: tests/playwright dependencies are missing; run 'npm install' in ${here}\n`,
    );
    return 1;
  }

  if (!process.env.FERROBASE_BIN) {
    // Always rebuild so the suite never runs against a stale test binary.
    console.log('building ferrobase-cli');
    run('cargo', ['build', '-p', 'ferrobase-cli'], { cwd: repo });
  }

  try {
    fs.accessSync(bin, fs.constants.X_OK);
  } catch {
    process.stderr.write(`error: ferrobase binary not found or not executable: ${bin}\n`);
    return 1;
  }

  const tmpRoot = (process.env.TMPDIR || '/tmp').replace(/\/$/, '');
  dataDir = fs.mkdtempSync(`${tmpRoot}/ferrobase-pw2.`);
  serverLog = path.join(dataDir, 'server.log');
  const port = await freePort();

  run(bin, ['superuser', '--dir', dataDir, 'upsert', superuserEmail, superuserPassword], {
    stdio: ['inherit', 'ignore', 'inherit'],
  });

  const logFd = fs.openSync(serverLog, 'w');
  const server = spawn(bin, ['serve', '--http', `127.0.0.1:${port}`, '--dir', dataDir], {
    stdio: ['inherit', logFd, logFd],
  });
  fs.closeSync(logFd);
  serverPid = server.pid ?? 0;
  serverExited = new Promise((resolve) => {
    server.on('exit', resolve);
  });
  // `bin` was checked above, so a spawn error is unexpected; keep it from
  // becoming an unhandled 'error' event and let the health loop fail instead.
  server.on('error', () => {});

  let healthy = false;
  for (let attempt = 0; attempt < 150; attempt += 1) {
    if (await healthOk(port)) {
      healthy = true;
      break;
    }
    if (!isAlive(serverPid)) break;
    await sleep(100);
  }
  if (!healthy) {
    process.stderr.write('error: ferrobase did not become healthy; server log:\n');
    try {
      process.stderr.write(fs.readFileSync(serverLog));
    } catch {
      // Log already gone; nothing more to show.
    }
    return 1;
  }

  if (!process.env.CHROMIUM_PATH) {
    // Reuse a cached Playwright Chromium when the installed @playwright/test
    // revision does not exactly match it (CHROMIUM_PATH passes executablePath).
    const candidate = findCachedChromium();
    if (candidate) process.env.CHROMIUM_PATH = candidate;
  }

  console.log(`ferrobase: http://127.0.0.1:${port} (data dir: ${dataDir})`);

  const result = spawnSync('npx', ['playwright', 'test', ...process.argv.slice(2)], {
    cwd: here,
    stdio: 'inherit',
    env: {
      ...process.env,
      FERROBASE_URL: `http://127.0.0.1:${port}`,
      FERROBASE_SUPERUSER_EMAIL: superuserEmail,
      FERROBASE_SUPERUSER_PASSWORD: superuserPassword,
    },
  });
  if (result.error) {
    const reason = result.error.code === 'ENOENT' ? 'command not found' : result.error.message;
    process.stderr.write(`npx: ${reason}\n`);
    return 127;
  }
  return exitStatusOf(result);
}

process.on('SIGINT', () => {
  void cleanup(130);
});
process.on('SIGTERM', () => {
  void cleanup(143);
});

let status = 0;
try {
  status = await main();
} catch (error) {
  if (error instanceof ScriptExit) {
    status = error.code;
  } else {
    process.stderr.write(`${error?.stack ?? String(error)}\n`);
    status = 1;
  }
}
await cleanup(status);