#!/usr/bin/env node
/**
 * Manual compatibility check: can PocketBase (Go) boot and serve a data
 * directory created and modified by Ferrobase?
 *
 * Node port of the former `scripts/compat/go_boot_rust_dir.sh`. The HTTP probe
 * and `_migrations` checks use fetch and Node's built-in `node:sqlite` instead
 * of inline Python.
 *
 * Environment: FERROBASE_BIN, GO_BIN, SKIP_BUILD, KEEP, TIMEOUT,
 * SUPERUSER_EMAIL, SUPERUSER_PASSWORD, MIGRATIONS_FIXTURE.
 */

import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { DatabaseSync } from 'node:sqlite';

const ROOT = path.resolve(import.meta.dirname, '../..');
const env = process.env;
let FERROBASE_BIN = env.FERROBASE_BIN || path.join(ROOT, 'target/debug/ferrobase');
let GO_BIN = env.GO_BIN || path.join(ROOT, 'target/oracle/pocketbase-go');
const SKIP_BUILD = env.SKIP_BUILD === '1';
const KEEP = env.KEEP === '1';
const TIMEOUT = Number(env.TIMEOUT || 30);
const SUPERUSER_EMAIL = env.SUPERUSER_EMAIL || 'go-oracle@example.com';
const SUPERUSER_PASSWORD = env.SUPERUSER_PASSWORD || 'oracle-pass-123';
const FIXTURE =
  env.MIGRATIONS_FIXTURE || path.join(ROOT, 'tests/fixtures/pocketbase_v0_42_3_migrations.txt');

if (!path.isAbsolute(FERROBASE_BIN)) FERROBASE_BIN = path.join(ROOT, FERROBASE_BIN);
if (!path.isAbsolute(GO_BIN)) GO_BIN = path.join(ROOT, GO_BIN);

const COLLECTION = 'oracle_probe';
const TITLE = 'hello-from-ferrobase';
const APP_NAME = 'ferrobase-oracle-probe';
const BACKUP = 'oracle_probe.zip';

let rustChild = null;
let goChild = null;
let tmpDir = '';
let port = 0;

const log = (...a) => console.log(`==> ${a.join(' ')}`);
const warn = (...a) => console.error(`warning: ${a.join(' ')}`);
const die = (msg) => {
  console.error(`error: ${msg}`);
  process.exit(1);
};

function isExecutable(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

function tail(label, file) {
  if (fs.existsSync(file)) {
    console.error(`--- ${label} log (last 40 lines): ${file} ---`);
    const lines = fs.readFileSync(file, 'utf8').split('\n');
    console.error(lines.slice(-40).join('\n'));
  }
}

async function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const p = srv.address().port;
      srv.close(() => resolve(p));
    });
  });
}

async function request(base, method, route, body = null, token = null) {
  const headers = {};
  if (body !== null) headers['Content-Type'] = 'application/json';
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(base + route, {
    method,
    headers,
    body: body === null ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(15000)
  });
  const text = await res.text();
  let parsed = {};
  try {
    parsed = text ? JSON.parse(text) : {};
  } catch {
    parsed = { raw: text };
  }
  return { status: res.status, body: parsed };
}

async function login(base) {
  const { status, body } = await request(base, 'POST', '/api/collections/_superusers/auth-with-password', {
    identity: SUPERUSER_EMAIL,
    password: SUPERUSER_PASSWORD
  });
  if (status !== 200) throw new Error(`superuser auth failed: ${status} ${JSON.stringify(body)}`);
  return body.token;
}

const assert = (cond, msg) => {
  if (!cond) throw new Error(msg);
};

async function seed(base) {
  const token = await login(base);
  await request(base, 'DELETE', `/api/collections/${COLLECTION}`, null, token);
  let r = await request(
    base,
    'POST',
    '/api/collections',
    { name: COLLECTION, type: 'base', fields: [{ name: 'title', type: 'text' }] },
    token
  );
  assert(r.status === 200, `create collection failed: ${r.status} ${JSON.stringify(r.body)}`);
  r = await request(base, 'POST', `/api/collections/${COLLECTION}/records`, { title: TITLE }, token);
  assert(r.status === 200, `create record failed: ${r.status} ${JSON.stringify(r.body)}`);
  r = await request(base, 'PATCH', '/api/settings', { meta: { appName: APP_NAME } }, token);
  assert(r.status === 200, `update settings failed: ${r.status} ${JSON.stringify(r.body)}`);
  r = await request(base, 'POST', '/api/backups', { name: BACKUP }, token);
  assert([200, 204].includes(r.status), `create backup failed: ${r.status} ${JSON.stringify(r.body)}`);
  console.log(`seeded ${COLLECTION} + record + appName=${APP_NAME} + backup ${BACKUP}`);
}

async function restore(base) {
  const token = await login(base);
  const r = await request(base, 'POST', `/api/backups/${BACKUP}/restore`, {}, token);
  assert([200, 204].includes(r.status), `restore failed: ${r.status} ${JSON.stringify(r.body)}`);
  console.log(`restore of ${BACKUP} returned ${r.status}`);
}

async function verify(base) {
  const token = await login(base);
  let r = await request(base, 'GET', `/api/collections/${COLLECTION}/records?perPage=1`, null, token);
  assert(r.status === 200, `list records failed: ${r.status} ${JSON.stringify(r.body)}`);
  const items = r.body.items || [];
  assert(items.length > 0, `record missing after Go boot: ${JSON.stringify(r.body)}`);
  assert(items[0].title === TITLE, `unexpected record: ${JSON.stringify(items[0])}`);
  r = await request(base, 'GET', '/api/settings', null, token);
  assert(r.status === 200, `read settings failed: ${r.status} ${JSON.stringify(r.body)}`);
  assert(
    r.body.meta && r.body.meta.appName === APP_NAME,
    `setting was not persisted: ${JSON.stringify(r.body)}`
  );
  console.log('verified record + settings through Go');
}

function checkMigrationRows(dbPath, phase) {
  const expected = fs
    .readFileSync(FIXTURE, 'utf8')
    .split(/\r?\n/)
    .filter((line) => line.trim())
    .map((line) => line.split('|', 1)[0]);
  const db = new DatabaseSync(dbPath);
  const rows = db.prepare('SELECT file, applied FROM _migrations ORDER BY applied, file').all();
  db.close();
  const files = rows.map((row) => row.file);
  assert(
    JSON.stringify(files) === JSON.stringify(expected),
    `${phase}: \`_migrations\` mismatch\n expected=${JSON.stringify(expected)}\n      got=${JSON.stringify(files)}`
  );
  assert(
    rows.every((row) => Number(row.applied) >= 1_000_000_000_000_000),
    `${phase}: applied timestamps are not Unix microseconds: ${JSON.stringify(rows)}`
  );
  assert(
    rows.every((row, i) => i === 0 || Number(rows[i - 1].applied) < Number(row.applied)),
    `${phase}: migration rows are not in Go apply order: ${JSON.stringify(rows)}`
  );
  console.log(`${phase}: ${rows.length} Go-compatible \`_migrations\` rows`);
}

async function waitForHealth(label, base, child, logFile) {
  const deadline = Date.now() + TIMEOUT * 1000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      tail(label, logFile);
      die(`${label} exited before becoming healthy`);
    }
    try {
      const res = await fetch(`${base}/api/health`, { signal: AbortSignal.timeout(1000) });
      if (res.ok) {
        log(`${label} is healthy at ${base}`);
        return;
      }
    } catch {
      // not up yet
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  tail(label, logFile);
  die(`${label} did not become healthy within ${TIMEOUT}s`);
}

function startServer(label, bin, args, cwd, logFile) {
  const fd = fs.openSync(logFile, 'w');
  const child = spawn(bin, args, { cwd, stdio: ['ignore', fd, fd] });
  child.on('error', (err) => warn(`${label} failed to start: ${err.message}`));
  return child;
}

async function stopChild(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill('SIGTERM');
  for (let i = 0; i < 50 && child.exitCode === null && child.signalCode === null; i += 1) {
    await new Promise((r) => setTimeout(r, 100));
  }
  if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
}

async function cleanup() {
  if (goChild) await stopChild(goChild);
  if (rustChild) await stopChild(rustChild);
  if (tmpDir) {
    if (KEEP) {
      log(`KEEP=1: kept ${tmpDir}`);
    } else {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }
}

async function main() {
  if (process.argv.includes('--help')) {
    console.log(`Usage: node tools/compat/go-boot-rust-dir.mjs

Environment:
  FERROBASE_BIN   Rust binary (default: target/debug/ferrobase)
  GO_BIN          Go PocketBase oracle (default: target/oracle/pocketbase-go)
  SKIP_BUILD=1    reuse existing binaries instead of cargo build
  KEEP=1          keep the temp data dirs and server logs
  TIMEOUT         seconds to wait for each server health check (default 30)`);
    return;
  }
  if (!fs.existsSync(FIXTURE)) die(`missing migration fixture: ${FIXTURE}`);

  if (!SKIP_BUILD) {
    const hasCargo = spawnSync('sh', ['-c', 'command -v cargo'], { stdio: 'ignore' }).status === 0;
    if (!hasCargo) die('cargo is required (or set SKIP_BUILD=1)');
    log('Building ferrobase-cli');
    const r = spawnSync('cargo', ['build', '-p', 'ferrobase-cli'], { cwd: ROOT, stdio: 'inherit' });
    if (r.status !== 0) die('cargo build -p ferrobase-cli failed');
  }
  if (!isExecutable(FERROBASE_BIN)) die(`Ferrobase binary not found: ${FERROBASE_BIN}`);
  if (!isExecutable(GO_BIN)) die(`Go PocketBase binary not found: ${GO_BIN} (set GO_BIN)`);

  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-go-boot.'));
  const data = path.join(tmpDir, 'pb_data');
  const rustCwd = path.join(tmpDir, 'rust-cwd');
  const goCwd = path.join(tmpDir, 'go-cwd');
  fs.mkdirSync(rustCwd, { recursive: true });
  fs.mkdirSync(goCwd, { recursive: true });

  process.on('SIGINT', async () => {
    await cleanup();
    process.exit(130);
  });
  process.on('SIGTERM', async () => {
    await cleanup();
    process.exit(143);
  });

  port = await freePort();
  let rustUrl = `http://127.0.0.1:${port}`;

  log(`Creating fresh data dir with Ferrobase: ${data}`);
  const su = spawnSync(
    FERROBASE_BIN,
    ['superuser', 'create', SUPERUSER_EMAIL, SUPERUSER_PASSWORD, '--dir', data],
    { stdio: 'inherit' }
  );
  if (su.status !== 0) die('failed to create the Ferrobase superuser');

  log(`Starting Ferrobase on ${rustUrl}`);
  rustChild = startServer(
    'Ferrobase',
    FERROBASE_BIN,
    ['serve', '--http', `127.0.0.1:${port}`, '--dir', data],
    rustCwd,
    path.join(tmpDir, 'rust.log')
  );
  await waitForHealth('Ferrobase', rustUrl, rustChild, path.join(tmpDir, 'rust.log'));
  await seed(rustUrl);

  log('Stopping Ferrobase');
  await stopChild(rustChild);
  rustChild = null;

  checkMigrationRows(path.join(data, 'data.db'), 'before Go');

  port = await freePort();
  let goUrl = `http://127.0.0.1:${port}`;
  log(`Starting Go PocketBase on the Ferrobase-created dir (${goUrl})`);
  goChild = startServer(
    'Go PocketBase',
    GO_BIN,
    ['serve', `--http=127.0.0.1:${port}`, `--dir=${data}`],
    goCwd,
    path.join(tmpDir, 'go.log')
  );
  await waitForHealth('Go PocketBase', goUrl, goChild, path.join(tmpDir, 'go.log'));
  await verify(goUrl);
  checkMigrationRows(path.join(data, 'data.db'), 'after Go');

  const backupZip = path.join(data, 'backups', BACKUP);
  if (!fs.existsSync(backupZip)) die(`Ferrobase backup was not created: ${backupZip}`);

  await stopChild(goChild);
  goChild = null;

  const restoreData = path.join(tmpDir, 'go-restore-data');
  fs.mkdirSync(path.join(restoreData, 'backups'), { recursive: true });
  fs.copyFileSync(backupZip, path.join(restoreData, 'backups', BACKUP));
  const gsu = spawnSync(
    GO_BIN,
    ['superuser', 'create', SUPERUSER_EMAIL, SUPERUSER_PASSWORD, '--dir', restoreData],
    { stdio: 'ignore' }
  );
  if (gsu.status !== 0) die('failed to create the restore-target superuser');

  port = await freePort();
  goUrl = `http://127.0.0.1:${port}`;
  log('Starting Go PocketBase on a fresh dir and restoring the Ferrobase backup');
  goChild = startServer(
    'Go PocketBase (restore target)',
    GO_BIN,
    ['serve', `--http=127.0.0.1:${port}`, `--dir=${restoreData}`],
    goCwd,
    path.join(tmpDir, 'go-restore.log')
  );
  await waitForHealth('Go PocketBase (restore target)', goUrl, goChild, path.join(tmpDir, 'go-restore.log'));
  await restore(goUrl);

  await new Promise((r) => setTimeout(r, 2000));
  await waitForHealth('Go PocketBase (restored)', goUrl, goChild, path.join(tmpDir, 'go-restore.log'));
  await verify(goUrl);
  checkMigrationRows(path.join(restoreData, 'data.db'), 'after Go restore');

  log('PASS: Go PocketBase booted, served, authenticated and restored a Ferrobase data dir');
}

try {
  await main();
} finally {
  await cleanup();
}
