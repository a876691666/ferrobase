#!/usr/bin/env node
/**
 * Differential compatibility harness for Ferrobase.
 *
 * Node port of the former `scripts/compat/oracle.sh`: builds the Go PocketBase
 * oracle and the Rust CLI, starts both on isolated temporary data dirs, waits
 * for `/api/health`, runs `tests/compat/diff-api.mjs`, and cleans up.
 *
 * Usage:
 *   npm run compat:oracle
 *   npm run compat:oracle -- --verbose
 *   CAPTURE_GOLDEN=1 npm run compat:oracle
 *   KEEP=1 npm run compat:oracle
 *
 * Environment: PB_ROOT, GO_BIN, RUST_BIN, GO_PORT, RUST_PORT, HEALTH_TIMEOUT,
 * KEEP, STRICT_PORTS, SKIP_BUILD, CAPTURE_GOLDEN, RUST_DEV, ORACLE_LABEL,
 * COMPAT_SU_EMAIL, COMPAT_SU_PASSWORD.
 */

import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';

const ROOT = path.resolve(import.meta.dirname, '../..');
const DIFF = path.join(ROOT, 'tests/compat/diff-api.mjs');

const env = process.env;
const PB_ROOT_RAW = env.PB_ROOT || path.join(ROOT, '..', 'pocketbase');
const PB_ROOT = fs.existsSync(PB_ROOT_RAW) ? path.resolve(PB_ROOT_RAW) : PB_ROOT_RAW;
let GO_BIN = env.GO_BIN || path.join(ROOT, 'target/oracle/pocketbase-go');
let RUST_BIN = env.RUST_BIN || path.join(ROOT, 'target/debug/ferrobase');
let GO_PORT = env.GO_PORT || '18090';
let RUST_PORT = env.RUST_PORT || '18091';
const HEALTH_TIMEOUT = Number(env.HEALTH_TIMEOUT || 30);
const KEEP = env.KEEP === '1';
const STRICT_PORTS = env.STRICT_PORTS === '1';
const SKIP_BUILD = env.SKIP_BUILD === '1';
const CAPTURE_GOLDEN = env.CAPTURE_GOLDEN === '1';
const RUST_DEV = env.RUST_DEV === '1';
const ORACLE_LABEL = env.ORACLE_LABEL || '';
const COMPAT_SU_EMAIL = env.COMPAT_SU_EMAIL || 'compat@example.com';
const COMPAT_SU_PASSWORD = env.COMPAT_SU_PASSWORD || 'compat-pass-123';

if (!path.isAbsolute(GO_BIN)) GO_BIN = path.join(ROOT, GO_BIN);
if (!path.isAbsolute(RUST_BIN)) RUST_BIN = path.join(ROOT, RUST_BIN);

let goChild = null;
let rustChild = null;
let tmpDir = '';

const log = (...a) => console.log(`==> ${a.join(' ')}`);
const warn = (...a) => console.error(`warning: ${a.join(' ')}`);
const die = (msg) => {
  console.error(`error: ${msg}`);
  process.exit(1);
};

function hasCmd(cmd) {
  const r = spawnSync('sh', ['-c', `command -v ${cmd}`], { stdio: 'ignore' });
  return r.status === 0;
}

function requireCmd(cmd, msg) {
  if (!hasCmd(cmd)) die(msg || `required command not found: ${cmd}`);
}

function tail(label, file) {
  if (fs.existsSync(file) && fs.statSync(file).size > 0) {
    console.error(`--- ${label} log (last 40 lines): ${file} ---`);
    const lines = fs.readFileSync(file, 'utf8').split('\n');
    console.error(lines.slice(-40).join('\n'));
  } else {
    console.error(`--- ${label} log is empty: ${file} ---`);
  }
}

function portIsBusy(port) {
  return new Promise((resolve) => {
    const srv = net.createServer();
    srv.once('error', () => resolve(true));
    srv.once('listening', () => srv.close(() => resolve(false)));
    srv.listen(Number(port), '127.0.0.1');
  });
}

async function resolvePort(requested, label, envName, avoid) {
  let port = Number(requested);
  let attempts = 0;
  if (avoid && port === avoid) port += 1;
  while (attempts < 50) {
    attempts += 1;
    if (avoid && port === avoid) {
      port += 1;
      continue;
    }
    if (!(await portIsBusy(port))) {
      if (port !== Number(requested)) {
        warn(
          `${label} port ${requested} is busy; using ${port} instead (set ${envName}=N, or STRICT_PORTS=1 to fail)`
        );
      }
      return port;
    }
    if (STRICT_PORTS) {
      die(
        `${label} port ${port} is already in use; stop that process or set ${envName} (running with STRICT_PORTS=1)`
      );
    }
    port += 1;
  }
  die(`could not find a free port for ${label} (tried ${requested}..${Number(requested) + 50})`);
}

function buildGoOracle() {
  if (isExecutable(GO_BIN)) {
    log(`Using Go oracle: ${GO_BIN}`);
    return;
  }
  if (!fs.existsSync(path.join(PB_ROOT, 'examples/base'))) {
    die(
      `Go oracle not found at ${GO_BIN} and ${PB_ROOT}/examples/base does not exist; set PB_ROOT and/or GO_BIN`
    );
  }
  requireCmd('go');
  log(`Building Go oracle from ${PB_ROOT}/examples/base`);
  fs.mkdirSync(path.dirname(GO_BIN), { recursive: true });
  const r = spawnSync('go', ['build', '-o', GO_BIN, '.'], {
    cwd: path.join(PB_ROOT, 'examples/base'),
    stdio: 'inherit'
  });
  if (r.status !== 0) {
    die('failed to build the Go oracle; set GO_BIN=/tmp/pb-oracle to reuse an existing binary');
  }
  if (!isExecutable(GO_BIN)) die(`go build did not produce an executable at ${GO_BIN}`);
}

function buildRustBin() {
  if (!SKIP_BUILD) {
    requireCmd('cargo');
    log('Building ferrobase-cli (cargo build -p ferrobase-cli)');
    const r = spawnSync('cargo', ['build', '-p', 'ferrobase-cli'], {
      cwd: ROOT,
      stdio: 'inherit'
    });
    if (r.status !== 0) die('cargo build -p ferrobase-cli failed');
  }
  if (!isExecutable(RUST_BIN)) {
    die(`Rust binary not found at ${RUST_BIN}; run cargo build -p ferrobase-cli or set RUST_BIN`);
  }
}

function isExecutable(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

function seedSuperusers(goData, rustData) {
  if (!COMPAT_SU_EMAIL) die('COMPAT_SU_EMAIL must not be empty');
  if (!COMPAT_SU_PASSWORD) die('COMPAT_SU_PASSWORD must not be empty');

  log(`Seeding superuser ${COMPAT_SU_EMAIL} into the Go data dir`);
  const g = spawnSync(
    GO_BIN,
    ['superuser', 'upsert', COMPAT_SU_EMAIL, COMPAT_SU_PASSWORD, '--dir', goData],
    { stdio: 'inherit' }
  );
  if (g.status !== 0) die('failed to seed the Go oracle superuser');

  log(`Seeding superuser ${COMPAT_SU_EMAIL} into the Rust data dir`);
  const r = spawnSync(
    RUST_BIN,
    ['superuser', '--dir', rustData, 'upsert', COMPAT_SU_EMAIL, COMPAT_SU_PASSWORD],
    { stdio: 'inherit' }
  );
  if (r.status !== 0) die('failed to seed the Ferrobase superuser');
}

function oracleLabel() {
  let describe = '';
  let version = '';
  const g = spawnSync('git', ['-C', PB_ROOT, 'describe', '--tags', '--always'], {
    encoding: 'utf8'
  });
  if (g.status === 0) describe = g.stdout.trim();
  if (isExecutable(GO_BIN)) {
    const v = spawnSync(GO_BIN, ['--version'], { encoding: 'utf8' });
    version = (v.stdout || '').split('\n')[0].trim();
  }
  if (describe) return `PocketBase ${describe}`;
  if (version) return version;
  return 'PocketBase Go oracle';
}

async function waitForHealth(label, url, child, logFile) {
  const deadline = Date.now() + HEALTH_TIMEOUT * 1000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      warn(`${label} exited before becoming healthy`);
      tail(label, logFile);
      return false;
    }
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (res.ok) {
        log(`${label} is healthy at ${url}`);
        return true;
      }
    } catch {
      // not up yet
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  warn(`${label} did not become healthy within ${HEALTH_TIMEOUT}s (${url})`);
  tail(label, logFile);
  return false;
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
  if (rustChild) await stopChild(rustChild);
  if (goChild) await stopChild(goChild);
  if (tmpDir) {
    if (KEEP) {
      log(`KEEP=1: temp dir kept at ${tmpDir}`);
    } else {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }
}

async function main() {
  if (process.argv.includes('--help')) {
    console.log(`Usage: node tools/compat/oracle.mjs [options passed to diff-api.mjs]

Environment:
  PB_ROOT         PocketBase checkout (default: ../pocketbase)
  GO_BIN          Go oracle binary (default: target/oracle/pocketbase-go)
  RUST_BIN        Ferrobase binary (default: target/debug/ferrobase)
  GO_PORT         Go oracle port (default: 18090)
  RUST_PORT       Ferrobase port (default: 18091)
  HEALTH_TIMEOUT  seconds to wait per server (default: 30)
  KEEP=1          keep temp data dirs/logs
  STRICT_PORTS=1  fail instead of shifting to a free port
  SKIP_BUILD=1    reuse existing binaries
  CAPTURE_GOLDEN=1 capture Go responses into tests/compat/golden
  RUST_DEV=1      start Ferrobase with --dev
  ORACLE_LABEL    label stored in golden files
  COMPAT_SU_EMAIL / COMPAT_SU_PASSWORD`);
    return;
  }
  if (!fs.existsSync(DIFF)) die(`missing ${DIFF}`);
  for (const [name, value] of [
    ['GO_PORT', GO_PORT],
    ['RUST_PORT', RUST_PORT],
    ['HEALTH_TIMEOUT', String(HEALTH_TIMEOUT)]
  ]) {
    if (!/^[0-9]+$/.test(String(value))) {
      die(`${name} must be a non-negative integer (got ${value})`);
    }
  }

  GO_PORT = await resolvePort(GO_PORT, 'Go', 'GO_PORT');
  RUST_PORT = await resolvePort(RUST_PORT, 'Rust', 'RUST_PORT', GO_PORT);

  buildGoOracle();
  buildRustBin();

  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-compat.'));
  const goData = path.join(tmpDir, 'go/data');
  const rustData = path.join(tmpDir, 'rust/data');
  const goCwd = path.join(tmpDir, 'go/cwd');
  const rustCwd = path.join(tmpDir, 'rust/cwd');
  const goLog = path.join(tmpDir, 'go/server.log');
  const rustLog = path.join(tmpDir, 'rust/server.log');
  fs.mkdirSync(goData, { recursive: true });
  fs.mkdirSync(rustData, { recursive: true });
  fs.mkdirSync(goCwd, { recursive: true });
  fs.mkdirSync(rustCwd, { recursive: true });

  process.on('SIGINT', async () => {
    await cleanup();
    process.exit(130);
  });
  process.on('SIGTERM', async () => {
    await cleanup();
    process.exit(143);
  });

  log(`Go data dir:   ${goData}`);
  log(`Rust data dir: ${rustData}`);

  seedSuperusers(goData, rustData);

  log(`Starting Go oracle on http://127.0.0.1:${GO_PORT}`);
  goChild = startServer(
    'Go oracle',
    GO_BIN,
    ['serve', `--http=127.0.0.1:${GO_PORT}`, `--dir=${goData}`],
    goCwd,
    goLog
  );
  if (!(await waitForHealth('Go oracle', `http://127.0.0.1:${GO_PORT}/api/health`, goChild, goLog))) {
    process.exitCode = 1;
    return;
  }

  const rustArgs = ['serve', '--http', `127.0.0.1:${RUST_PORT}`, '--dir', rustData];
  if (RUST_DEV) rustArgs.push('--dev');
  log(`Starting Ferrobase on http://127.0.0.1:${RUST_PORT}`);
  rustChild = startServer('Ferrobase', RUST_BIN, rustArgs, rustCwd, rustLog);
  if (
    !(await waitForHealth(
      'Ferrobase',
      `http://127.0.0.1:${RUST_PORT}/api/health`,
      rustChild,
      rustLog
    ))
  ) {
    process.exitCode = 1;
    return;
  }

  const label = ORACLE_LABEL || oracleLabel();
  const args = [
    DIFF,
    '--go',
    `http://127.0.0.1:${GO_PORT}`,
    '--rust',
    `http://127.0.0.1:${RUST_PORT}`,
    '--superuser-email',
    COMPAT_SU_EMAIL,
    '--superuser-password',
    COMPAT_SU_PASSWORD,
    ...process.argv.slice(2)
  ];
  if (CAPTURE_GOLDEN) {
    args.splice(2, 0, '--capture-golden', path.join(ROOT, 'tests/compat/golden'), '--oracle-label', label);
    log('Capturing Go goldens and comparing Ferrobase against them');
  } else {
    log(`Running differential cases (oracle=http://127.0.0.1:${GO_PORT}, ferrobase=http://127.0.0.1:${RUST_PORT})`);
  }

  const r = spawnSync(process.execPath, args, { cwd: ROOT, stdio: 'inherit' });
  const status = r.status ?? 1;
  if (status !== 0) {
    tail('Go oracle', goLog);
    tail('Ferrobase', rustLog);
  }
  process.exitCode = status;
}

try {
  await main();
} finally {
  await cleanup();
}
