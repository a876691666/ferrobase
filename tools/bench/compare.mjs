#!/usr/bin/env node
/**
 * Fair, reproducible Rust Ferrobase vs Go PocketBase HTTP benchmark.
 *
 * Node.js built-ins only (Node >= 22). The harness:
 *
 *  1. starts the Go PocketBase oracle and the Rust Ferrobase server on
 *     separate, freshly created temporary data directories (both bound to
 *     127.0.0.1),
 *  2. seeds the same superuser, the same collections and the same number of
 *     records over the public HTTP API,
 *  3. warms up and then measures identical HTTP workloads with HTTP/1.1
 *     keep-alive: health, warm list, filtered+sorted list, create, update and
 *     (optionally) delete,
 *  4. repeats every cell for several rounds while alternating which server
 *     runs first, and reports per-round raw numbers, medians and spread.
 *
 * Setup problems (missing binary, failed seed, unhealthy server, crashed
 * process) are fatal (non-zero exit). Per-request noise (a 5xx, a timeout under
 * overload) is recorded in the results but does not fail the run; pass
 * `--strict` to also fail when any measured request fails.
 *
 * Usage:
 *
 *   npm run bench:compare
 *   npm run bench:compare -- --rounds 3 --concurrency 1,8,32
 *   node tools/bench/compare.mjs --duration-ms 1500 --warmup-ms 400 --out /tmp/bench
 *
 * Environment:
 *   GO_BIN, RUST_BIN, PB_ROOT, SKIP_BUILD,
 *   BENCH_ROUNDS, BENCH_CONCURRENCY, BENCH_DURATION_MS, BENCH_WARMUP_MS,
 *   BENCH_SEED_RECORDS, BENCH_PATCH_POOL, BENCH_DELETE_COUNT, BENCH_DELETE,
 *   BENCH_OUT, BENCH_GO_PORT, BENCH_RUST_PORT, BENCH_SU_EMAIL,
 *   BENCH_SU_PASSWORD, KEEP.
 *
 * The harness never touches production Rust code and never downloads anything.
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';

const ROOT = path.resolve(import.meta.dirname, '..', '..');
const DEFAULT_OUT = path.join(ROOT, 'docs/bench/compare');
const NODE_MAJOR = Number(process.versions.node.split('.')[0]);

let requestTimeoutMs = 3000;

const env = process.env;

const SU_EMAIL = env.BENCH_SU_EMAIL || 'bench@example.com';
const SU_PASSWORD = env.BENCH_SU_PASSWORD || 'bench-pass-123';

const READ_COLLECTION = 'bench_read';
const WRITE_COLLECTION = 'bench_write';
const UPDATE_COLLECTION = 'bench_update';
const COLLECTIONS = [READ_COLLECTION, WRITE_COLLECTION, UPDATE_COLLECTION];

const CATEGORIES = ['alpha', 'beta', 'gamma'];

class FatalError extends Error {}

const log = (...args) => console.log(`==> ${args.join(' ')}`);
const warn = (...args) => console.error(`warning: ${args.join(' ')}`);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function fatal(message) {
  throw new FatalError(message);
}

function isExecutable(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

function requireCmd(cmd, message) {
  const r = spawnSync('sh', ['-c', `command -v ${cmd}`], { stdio: 'ignore' });
  if (r.status !== 0) fatal(message || `required command not found: ${cmd}`);
}

function runCapture(bin, args, opts = {}) {
  const r = spawnSync(bin, args, {
    cwd: opts.cwd,
    encoding: 'utf8',
    timeout: opts.timeoutMs ?? 30_000
  });
  return {
    status: r.status,
    stdout: (r.stdout || '').trim(),
    stderr: (r.stderr || '').trim(),
    error: r.error || null
  };
}

function shellQuote(value) {
  if (/^[A-Za-z0-9_./:=,-]+$/.test(value)) return value;
  return `'${String(value).replaceAll("'", `'\\''`)}'`;
}

function requestedCommand() {
  return process.argv.map(shellQuote).join(' ');
}

function npmCommand() {
  const event = env.npm_lifecycle_event;
  if (!event) return null;
  const extra = process.argv.slice(2).map(shellQuote).join(' ');
  return `npm run ${event}${extra ? ` -- ${extra}` : ''}`;
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

function positiveInt(name, raw, min = 1) {
  const value = Number(raw);
  if (!Number.isInteger(value) || value < min) {
    fatal(`${name} must be an integer >= ${min} (got ${JSON.stringify(raw)})`);
  }
  return value;
}

function parseConcurrencies(raw) {
  const values = String(raw)
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => positiveInt('concurrency', part));
  if (values.length === 0) fatal('--concurrency must list at least one positive integer');
  return [...new Set(values)].sort((a, b) => a - b);
}

function parseArgs(argv) {
  const cfg = {
    rounds: positiveInt('BENCH_ROUNDS', env.BENCH_ROUNDS || 3),
    concurrencies: parseConcurrencies(env.BENCH_CONCURRENCY || '1,8,32'),
    durationMs: positiveInt('BENCH_DURATION_MS', env.BENCH_DURATION_MS || 1200),
    warmupMs: positiveInt('BENCH_WARMUP_MS', env.BENCH_WARMUP_MS || 500, 0),
    seedRecords: positiveInt('BENCH_SEED_RECORDS', env.BENCH_SEED_RECORDS || 500),
    patchPool: positiveInt('BENCH_PATCH_POOL', env.BENCH_PATCH_POOL || 200),
    deleteCount: positiveInt('BENCH_DELETE_COUNT', env.BENCH_DELETE_COUNT || 300),
    deleteWarmup: 20,
    deleteEnabled: env.BENCH_DELETE !== '0',
    only: env.BENCH_ONLY ? env.BENCH_ONLY.split(',').map((value) => value.trim()).filter(Boolean) : null,
    out: path.resolve(ROOT, env.BENCH_OUT || DEFAULT_OUT),
    keep: env.KEEP === '1',
    strict: false,
    healthTimeoutSec: positiveInt('HEALTH_TIMEOUT', env.HEALTH_TIMEOUT || 30),
    requestTimeoutMs: positiveInt('BENCH_REQUEST_TIMEOUT_MS', env.BENCH_REQUEST_TIMEOUT_MS || 3000),
    goPort: positiveInt('BENCH_GO_PORT', env.BENCH_GO_PORT || 18090, 0),
    rustPort: positiveInt('BENCH_RUST_PORT', env.BENCH_RUST_PORT || 18091, 0),
    skipBuild: env.SKIP_BUILD === '1'
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const next = () => {
      const value = argv[++i];
      if (value === undefined) fatal(`${arg} requires a value`);
      return value;
    };
    switch (arg) {
      case '--help':
      case '-h':
        printUsage();
        process.exit(0);
        break;
      case '--rounds':
        cfg.rounds = positiveInt('--rounds', next());
        break;
      case '--concurrency':
        cfg.concurrencies = parseConcurrencies(next());
        break;
      case '--duration-ms':
        cfg.durationMs = positiveInt('--duration-ms', next());
        break;
      case '--warmup-ms':
        cfg.warmupMs = positiveInt('--warmup-ms', next(), 0);
        break;
      case '--seed-records':
        cfg.seedRecords = positiveInt('--seed-records', next());
        break;
      case '--patch-pool':
        cfg.patchPool = positiveInt('--patch-pool', next());
        break;
      case '--delete-count':
        cfg.deleteCount = positiveInt('--delete-count', next());
        break;
      case '--no-delete':
        cfg.deleteEnabled = false;
        break;
      case '--only':
        cfg.only = next().split(',').map((value) => value.trim()).filter(Boolean);
        break;
      case '--out':
        cfg.out = path.resolve(ROOT, next());
        break;
      case '--keep':
        cfg.keep = true;
        break;
      case '--strict':
        cfg.strict = true;
        break;
      case '--go-port':
        cfg.goPort = positiveInt('--go-port', next(), 0);
        break;
      case '--rust-port':
        cfg.rustPort = positiveInt('--rust-port', next(), 0);
        break;
      default:
        fatal(`unknown argument: ${arg} (try --help)`);
    }
  }

  if (cfg.rounds < 3) {
    warn(`only ${cfg.rounds} round(s); the committed results use at least 3 rounds`);
  }
  return cfg;
}

function printUsage() {
  console.log(`Usage: node tools/bench/compare.mjs [options]

Options:
  --rounds N          rounds per concurrency (default 3; use >= 3 for results)
  --concurrency LIST  comma-separated concurrency levels (default 1,8,32)
  --duration-ms N     measured duration per timed cell (default 1200)
  --warmup-ms N       warmup duration per timed cell (default 300)
  --seed-records N    immutable records in the read collection (default 500)
  --patch-pool N      records rotated through by the update workload (default 200)
  --delete-count N    records deleted by the delete workload (default 300)
  --no-delete         skip the delete workload (enabled by default)
  --out PATH          output base path without extension (default docs/bench/compare)
  --keep              keep per-round data dirs and server logs
  --strict            exit non-zero when any measured request fails
  --go-port N         preferred Go port (default 18090, shifted if busy)
  --rust-port N       preferred Rust port (default 18091, shifted if busy)

Environment: GO_BIN, RUST_BIN, PB_ROOT, SKIP_BUILD, KEEP, HEALTH_TIMEOUT,
BENCH_* equivalents of the options above.`);
}

// ---------------------------------------------------------------------------
// Binaries, environment and server lifecycle
// ---------------------------------------------------------------------------

function goBinPath() {
  const raw = env.GO_BIN || path.join(ROOT, 'target/oracle/pocketbase-go');
  return path.isAbsolute(raw) ? raw : path.resolve(ROOT, raw);
}

function rustBinPath() {
  const raw = env.RUST_BIN || path.join(ROOT, 'target/release/ferrobase');
  return path.isAbsolute(raw) ? raw : path.resolve(ROOT, raw);
}

function pbRootPath() {
  const raw = env.PB_ROOT || path.join(ROOT, '..', 'pocketbase');
  const resolved = path.resolve(ROOT, raw);
  return fs.existsSync(resolved) ? resolved : null;
}

const GO_BIN = goBinPath();
const RUST_BIN = rustBinPath();

function ensureBinaries(cfg) {
  if (!isExecutable(GO_BIN)) {
    const pbRoot = pbRootPath();
    if (pbRoot && fs.existsSync(path.join(pbRoot, 'examples/base'))) {
      requireCmd('go', 'Go oracle is missing and the Go toolchain is not available');
      log(`Go oracle missing; building it from ${pbRoot}/examples/base`);
      fs.mkdirSync(path.dirname(GO_BIN), { recursive: true });
      const build = spawnSync('go', ['build', '-o', GO_BIN, '.'], {
        cwd: path.join(pbRoot, 'examples/base'),
        stdio: 'inherit'
      });
      if (build.status !== 0) fatal('go build of the PocketBase oracle failed');
    }
    if (!isExecutable(GO_BIN)) {
      fatal(
        `Go oracle not found at ${GO_BIN}; use the documented oracle path ` +
          '(target/oracle/pocketbase-go), set GO_BIN, or set PB_ROOT to a PocketBase checkout'
      );
    }
  }

  if (!isExecutable(RUST_BIN)) {
    if (cfg.skipBuild) fatal(`Rust binary not found at ${RUST_BIN} and SKIP_BUILD=1`);
    requireCmd('cargo', `Rust binary not found at ${RUST_BIN} and cargo is not available`);
    log('Rust binary missing; running cargo build --release -p ferrobase-cli');
    const build = spawnSync('cargo', ['build', '--release', '-p', 'ferrobase-cli'], {
      cwd: ROOT,
      stdio: 'inherit'
    });
    if (build.status !== 0) fatal('cargo build --release -p ferrobase-cli failed');
    if (!isExecutable(RUST_BIN)) fatal(`release build did not produce ${RUST_BIN}`);
  }
  log(`Go oracle:  ${GO_BIN}`);
  log(`Ferrobase:  ${RUST_BIN}`);
}

async function sha256File(file) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    const stream = fs.createReadStream(file);
    stream.on('data', (chunk) => hash.update(chunk));
    stream.on('end', () => resolve(hash.digest('hex')));
    stream.on('error', reject);
  });
}

function gitInfo() {
  if (!fs.existsSync(path.join(ROOT, '.git')) && !fs.existsSync(path.join(ROOT, '..', '.git'))) {
    return null;
  }
  const head = runCapture('git', ['-C', ROOT, 'rev-parse', 'HEAD']);
  const branch = runCapture('git', ['-C', ROOT, 'rev-parse', '--abbrev-ref', 'HEAD']);
  const describe = runCapture('git', ['-C', ROOT, 'describe', '--tags', '--always']);
  const status = runCapture('git', ['-C', ROOT, 'status', '--porcelain']);
  if (head.status !== 0) return null;
  return {
    branch: branch.status === 0 ? branch.stdout : null,
    head: head.stdout,
    describe: describe.status === 0 ? describe.stdout : null,
    dirty: status.status === 0 && status.stdout.length > 0,
    statusSummary:
      status.status === 0
        ? status.stdout
            .split('\n')
            .filter(Boolean)
            .slice(0, 12)
        : []
  };
}

function environmentInfo() {
  const cpus = os.cpus();
  let osName = `${os.type()} ${os.release()}`;
  if (os.platform() === 'darwin') {
    const sw = runCapture('sw_vers', []);
    if (sw.status === 0) osName = sw.stdout.replaceAll('\n', '; ');
    const chip = runCapture('sysctl', ['-n', 'machdep.cpu.brand_string']);
    if (chip.status === 0 && chip.stdout) cpus[0] = { ...cpus[0], model: chip.stdout };
  } else if (os.platform() === 'linux') {
    try {
      const release = fs.readFileSync('/etc/os-release', 'utf8');
      const pretty = /^PRETTY_NAME=(.*)$/m.exec(release);
      if (pretty) osName = pretty[1].replace(/^"|"$/g, '');
    } catch {
      // keep the uname-style name
    }
  }
  return {
    platform: os.platform(),
    release: os.release(),
    arch: os.arch(),
    osName,
    cpuModel: cpus[0] ? cpus[0].model.trim() : 'unknown',
    cpuCores: cpus.length,
    totalMemBytes: os.totalmem(),
    totalMemGiB: Number((os.totalmem() / 1024 ** 3).toFixed(2)),
    loadavg: os.loadavg(),
    nodeVersion: process.version,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone
  };
}

function probeServerVersions() {
  const goBinaryVersion = runCapture(GO_BIN, ['--version']);
  const rustBinaryVersion = runCapture(RUST_BIN, ['--version']);
  const pbRoot = pbRootPath();
  let goSource = null;
  if (pbRoot) {
    const describe = runCapture('git', ['-C', pbRoot, 'describe', '--tags', '--always']);
    const commit = runCapture('git', ['-C', pbRoot, 'rev-parse', 'HEAD']);
    goSource = {
      root: pbRoot,
      describe: describe.status === 0 ? describe.stdout : null,
      commit: commit.status === 0 ? commit.stdout : null
    };
  }
  return {
    go: {
      binaryVersion: goBinaryVersion.status === 0 ? goBinaryVersion.stdout : null,
      source: goSource
    },
    rust: {
      binaryVersion: rustBinaryVersion.status === 0 ? rustBinaryVersion.stdout : null
    }
  };
}

async function portIsBusy(port) {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once('error', () => resolve(true));
    server.once('listening', () => server.close(() => resolve(false)));
    server.listen(port, '127.0.0.1');
  });
}

async function resolveFreePort(requested, label, avoid) {
  let port = requested;
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (avoid && port === avoid) {
      port += 1;
      continue;
    }
    if (!(await portIsBusy(port))) {
      if (port !== requested) warn(`${label} port ${requested} is busy; using ${port}`);
      return port;
    }
    port += 1;
  }
  fatal(`could not find a free ${label} port near ${requested}`);
}

const children = new Set();
let tempRoot = '';

function startServer(label, bin, args, cwd, logFile) {
  const fd = fs.openSync(logFile, 'w');
  const child = spawn(bin, args, { cwd, stdio: ['ignore', fd, fd] });
  fs.closeSync(fd);
  child.__label = label;
  child.__logFile = logFile;
  child.on('error', (error) => warn(`${label} failed to start: ${error.message}`));
  children.add(child);
  return child;
}

async function stopServer(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill('SIGTERM');
  const deadline = Date.now() + 5000;
  while (child.exitCode === null && child.signalCode === null && Date.now() < deadline) {
    await sleep(50);
  }
  if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
}

function tailLog(label, logFile, lines = 40) {
  if (!logFile || !fs.existsSync(logFile)) return;
  const text = fs.readFileSync(logFile, 'utf8').trim();
  if (!text) return;
  console.error(`--- ${label} log (last ${lines} lines): ${logFile} ---`);
  console.error(text.split('\n').slice(-lines).join('\n'));
}

async function stopAllChildren() {
  await Promise.all([...children].map((child) => stopServer(child)));
  children.clear();
}

function dirSize(dir) {
  let total = 0;
  const stack = [dir];
  while (stack.length > 0) {
    const current = stack.pop();
    let entries;
    try {
      entries = fs.readdirSync(current, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      try {
        if (entry.isDirectory()) stack.push(full);
        else if (entry.isFile()) total += fs.statSync(full).size;
      } catch {
        // removed while walking
      }
    }
  }
  return total;
}

// ---------------------------------------------------------------------------
// Minimal HTTP client (keep-alive agents for measurement)
// ---------------------------------------------------------------------------

function makeAgent(concurrency) {
  return new http.Agent({
    keepAlive: true,
    keepAliveMsecs: 1000,
    maxSockets: concurrency,
    maxFreeSockets: concurrency
  });
}

/**
 * One HTTP request. Response bodies are drained (not parsed), so the measured
 * latency covers the complete response. `agent: false` opens a one-shot
 * connection, which is what setup/health requests use.
 */
function httpCall(server, method, pathName, options = {}) {
  return new Promise((resolve) => {
    const started = performance.now();
    const headers = {};
    let payload = null;
    if (options.token) headers.Authorization = `Bearer ${options.token}`;
    if (options.body !== undefined) {
      payload = Buffer.from(JSON.stringify(options.body));
      headers['Content-Type'] = 'application/json';
      headers['Content-Length'] = String(payload.length);
    }
    let settled = false;
    const finish = (error, status, text) => {
      if (settled) return;
      settled = true;
      resolve({
        error,
        status,
        text: text || '',
        latencyMs: performance.now() - started,
        ok: !error && status >= 200 && status < 300
      });
    };
    const request = http.request(
      {
        hostname: server.hostname,
        port: server.port,
        method,
        path: pathName,
        headers,
        agent: options.agent === undefined ? false : options.agent
      },
      (response) => {
        response.resume();
        response.on('end', () => finish(null, response.statusCode, ''));
        response.on('error', (error) => finish(error, 0, ''));
      }
    );
    request.setTimeout(options.timeoutMs ?? 30_000, () => {
      request.destroy(new Error(`request timeout after ${options.timeoutMs ?? 30_000}ms`));
    });
    request.on('error', (error) => finish(error, 0, ''));
    if (payload) request.write(payload);
    request.end();
  });
}

/** Like httpCall but returns the body (setup only; response bodies are small). */
function httpJson(server, method, pathName, options = {}) {
  return new Promise((resolve) => {
    const started = performance.now();
    const headers = {};
    let payload = null;
    if (options.token) headers.Authorization = `Bearer ${options.token}`;
    if (options.body !== undefined) {
      payload = Buffer.from(JSON.stringify(options.body));
      headers['Content-Type'] = 'application/json';
      headers['Content-Length'] = String(payload.length);
    }
    let settled = false;
    const finish = (error, status, text) => {
      if (settled) return;
      settled = true;
      let json = null;
      if (text) {
        try {
          json = JSON.parse(text);
        } catch {
          json = null;
        }
      }
      resolve({
        error,
        status,
        text,
        json,
        latencyMs: performance.now() - started,
        ok: !error && status >= 200 && status < 300
      });
    };
    const request = http.request(
      {
        hostname: server.hostname,
        port: server.port,
        method,
        path: pathName,
        headers,
        agent: options.agent === undefined ? false : options.agent
      },
      (response) => {
        const chunks = [];
        let size = 0;
        response.on('data', (chunk) => {
          size += chunk.length;
          if (size <= 1_000_000) chunks.push(chunk);
        });
        response.on('end', () => finish(null, response.statusCode, Buffer.concat(chunks).toString('utf8')));
        response.on('error', (error) => finish(error, 0, ''));
      }
    );
    request.setTimeout(options.timeoutMs ?? 30_000, () => {
      request.destroy(new Error(`request timeout after ${options.timeoutMs ?? 30_000}ms`));
    });
    request.on('error', (error) => finish(error, 0, ''));
    if (payload) request.write(payload);
    request.end();
  });
}

async function waitForHealth(label, server, child, cfg) {
  const deadline = Date.now() + cfg.healthTimeoutSec * 1000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      fatal(`${label} exited before becoming healthy`);
    }
    try {
      const response = await httpCall(server, 'GET', '/api/health', { timeoutMs: 1000 });
      if (response.status === 200) return;
    } catch {
      // not up yet
    }
    await sleep(100);
  }
  fatal(`${label} did not become healthy within ${cfg.healthTimeoutSec}s`);
}

// ---------------------------------------------------------------------------
// Seeding (same superuser, collections and records on both servers)
// ---------------------------------------------------------------------------

async function poolMap(items, concurrency, fn) {
  let next = 0;
  const workers = Array.from({ length: Math.min(concurrency, items.length) }, async () => {
    for (;;) {
      const index = next;
      next += 1;
      if (index >= items.length) return;
      await fn(items[index], index);
    }
  });
  await Promise.all(workers);
}

function recordBody(name, score) {
  return {
    name,
    category: CATEGORIES[score % CATEGORIES.length],
    score,
    active: score % 2 === 0,
    note: `seed record ${name}`
  };
}

function collectionDefinition(name) {
  return {
    name,
    type: 'base',
    fields: [
      { name: 'name', type: 'text', required: true },
      { name: 'category', type: 'text' },
      { name: 'score', type: 'number' },
      { name: 'active', type: 'bool' },
      { name: 'note', type: 'text' }
    ]
  };
}

function seedSuperuser(label, bin, isGo, dataDir) {
  const args = isGo
    ? ['superuser', 'upsert', SU_EMAIL, SU_PASSWORD, '--dir', dataDir]
    : ['superuser', '--dir', dataDir, 'upsert', SU_EMAIL, SU_PASSWORD];
  const result = spawnSync(bin, args, { encoding: 'utf8', timeout: 60_000 });
  if (result.status !== 0) {
    fatal(
      `failed to seed the ${label} superuser (exit ${result.status}):\n` +
        `${(result.stderr || result.stdout || '').trim()}`
    );
  }
}

async function setupServer(server, cfg) {
  const agent = makeAgent(16);
  try {
    const auth = await httpJson(
      server,
      'POST',
      '/api/collections/_superusers/auth-with-password',
      { body: { identity: SU_EMAIL, password: SU_PASSWORD }, agent }
    );
    if (!auth.ok || !auth.json || typeof auth.json.token !== 'string') {
      fatal(
        `${server.label} superuser authentication failed: ${auth.error ? auth.error.message : `HTTP ${auth.status}`} ` +
          `${(auth.text || '').slice(0, 300)}`
      );
    }
    server.token = auth.json.token;

    for (const name of COLLECTIONS) {
      const removed = await httpJson(server, 'DELETE', `/api/collections/${name}`, {
        token: server.token,
        agent
      });
      if (removed.error || (removed.status !== 204 && removed.status !== 404)) {
        fatal(
          `${server.label}: could not clear collection ${name}: ` +
            `${removed.error ? removed.error.message : `HTTP ${removed.status}`}`
        );
      }
      const created = await httpJson(server, 'POST', '/api/collections', {
        token: server.token,
        agent,
        body: collectionDefinition(name)
      });
      if (created.error || created.status !== 200) {
        fatal(
          `${server.label}: could not create collection ${name}: ` +
            `${created.error ? created.error.message : `HTTP ${created.status}`} ` +
            `${(created.text || '').slice(0, 300)}`
        );
      }
    }

    const seedIndices = Array.from({ length: cfg.seedRecords }, (_, index) => index);
    await poolMap(seedIndices, 16, async (index) => {
      const response = await httpJson(server, 'POST', `/api/collections/${READ_COLLECTION}/records`, {
        token: server.token,
        agent,
        body: recordBody(`seed-${index}`, index)
      });
      if (!response.ok || !response.json || typeof response.json.id !== 'string') {
        fatal(
          `${server.label}: seeding record ${index} failed: ` +
            `${response.error ? response.error.message : `HTTP ${response.status}`} ` +
            `${(response.text || '').slice(0, 300)}`
        );
      }
    });

    const patchIds = new Array(cfg.patchPool);
    const patchIndices = Array.from({ length: cfg.patchPool }, (_, index) => index);
    await poolMap(patchIndices, 16, async (index) => {
      const response = await httpJson(
        server,
        'POST',
        `/api/collections/${UPDATE_COLLECTION}/records`,
        {
          token: server.token,
          agent,
          body: recordBody(`patch-${index}`, index)
        }
      );
      if (!response.ok || !response.json || typeof response.json.id !== 'string') {
        fatal(
          `${server.label}: seeding update record ${index} failed: ` +
            `${response.error ? response.error.message : `HTTP ${response.status}`} ` +
            `${(response.text || '').slice(0, 300)}`
        );
      }
      patchIds[index] = response.json.id;
    });

    server.patchIds = patchIds;
    server.seededReadRecords = cfg.seedRecords;
    server.seededUpdateRecords = cfg.patchPool;
  } finally {
    agent.destroy();
  }
}

// ---------------------------------------------------------------------------
// Workloads and load generation
// ---------------------------------------------------------------------------

const WORKLOADS = [
  {
    id: 'health',
    label: 'GET /api/health',
    method: 'GET',
    auth: false,
    path: '/api/health',
    timed: true
  },
  {
    id: 'list',
    label: `GET /api/collections/${READ_COLLECTION}/records?perPage=50`,
    method: 'GET',
    auth: true,
    path: `/api/collections/${READ_COLLECTION}/records?perPage=50`,
    timed: true
  },
  {
    id: 'filter_sort',
    label: `GET .../records?perPage=50&filter=(category='alpha')&sort=-score`,
    method: 'GET',
    auth: true,
    path:
      `/api/collections/${READ_COLLECTION}/records?perPage=50` +
      `&filter=${encodeURIComponent("(category='alpha')")}&sort=-score`,
    timed: true
  },
  {
    id: 'create',
    label: `POST /api/collections/${WRITE_COLLECTION}/records`,
    method: 'POST',
    auth: true,
    path: `/api/collections/${WRITE_COLLECTION}/records`,
    timed: true
  },
  {
    id: 'update',
    label: `PATCH /api/collections/${UPDATE_COLLECTION}/records/{id}`,
    method: 'PATCH',
    auth: true,
    timed: true
  },
  {
    id: 'delete',
    label: `DELETE /api/collections/${WRITE_COLLECTION}/records/{id}`,
    method: 'DELETE',
    auth: true,
    timed: false
  }
];

function activeWorkloads(cfg) {
  return WORKLOADS.filter(
    (workload) =>
      (cfg.deleteEnabled || workload.id !== 'delete') &&
      (!cfg.only || cfg.only.includes(workload.id))
  );
}

function deletePoolKey(round, concurrency) {
  return `${round}:${concurrency}`;
}

async function createDeletePool(server, round, concurrency, count) {
  const agent = makeAgent(16);
  const ids = new Array(count);
  try {
    const indices = Array.from({ length: count }, (_, index) => index);
    await poolMap(indices, 16, async (index) => {
      const body = recordBody(`delete-${round}-${concurrency}-${index}`, index);
      const response = await httpJson(
        server,
        'POST',
        `/api/collections/${WRITE_COLLECTION}/records`,
        { token: server.token, agent, body }
      );
      if (!response.ok || !response.json || typeof response.json.id !== 'string') {
        fatal(
          `${server.label}: could not build the delete pool: ` +
            `${response.error ? response.error.message : `HTTP ${response.status}`} ` +
            `${(response.text || '').slice(0, 300)}`
        );
      }
      ids[index] = response.json.id;
    });
  } finally {
    agent.destroy();
  }
  server.deleteQueues.set(deletePoolKey(round, concurrency), ids);
  return ids;
}

function issueRequest(server, workload, seq, concurrency, round, agent, queue) {
  let method = workload.method;
  let pathName = workload.path;

  if (workload.id === 'create') {
    pathName = `/api/collections/${WRITE_COLLECTION}/records`;
    method = 'POST';
    const body = {
      name: `create-${round}-${concurrency}-${seq}`,
      category: CATEGORIES[seq % CATEGORIES.length],
      score: seq % 1000,
      active: seq % 2 === 0,
      note: `created by workload ${seq}`
    };
    return httpCall(server, method, pathName, {
      token: workload.auth ? server.token : null,
      body,
      agent,
      timeoutMs: requestTimeoutMs
    });
  }

  if (workload.id === 'update') {
    const id = server.patchIds[seq % server.patchIds.length];
    pathName = `/api/collections/${UPDATE_COLLECTION}/records/${id}`;
    method = 'PATCH';
    const body = {
      score: seq % 1000,
      note: `updated by workload ${round}-${concurrency}-${seq}`
    };
    return httpCall(server, method, pathName, {
      token: server.token,
      body,
      agent,
      timeoutMs: requestTimeoutMs
    });
  }

  if (workload.id === 'delete') {
    const id = queue.shift();
    if (!id) return Promise.resolve(null);
    pathName = `/api/collections/${WRITE_COLLECTION}/records/${id}`;
    method = 'DELETE';
    return httpCall(server, method, pathName, {
      token: server.token,
      agent,
      timeoutMs: requestTimeoutMs
    });
  }

  return httpCall(server, method, pathName, {
    token: workload.auth ? server.token : null,
    agent,
    timeoutMs: requestTimeoutMs
  });
}

function percentile(sorted, p) {
  if (sorted.length === 0) return null;
  const rank = Math.ceil((p / 100) * sorted.length);
  return sorted[Math.min(sorted.length - 1, Math.max(0, rank - 1))];
}

function roundTo(value, digits) {
  if (value === null || value === undefined || !Number.isFinite(value)) return null;
  return Number(value.toFixed(digits));
}

function buildMetrics({ latencies, requests, httpErrors, networkErrors, elapsedMs }) {
  const sorted = latencies.slice().sort((a, b) => a - b);
  const errors = httpErrors + networkErrors;
  const attempts = requests + networkErrors;
  return {
    requests,
    httpErrors,
    networkErrors,
    errors,
    errorRate: attempts > 0 ? roundTo(errors / attempts, 6) : 0,
    elapsedMs: roundTo(elapsedMs, 3),
    rps: elapsedMs > 0 ? roundTo(requests / (elapsedMs / 1000), 2) : 0,
    p50Ms: roundTo(percentile(sorted, 50), 4),
    p95Ms: roundTo(percentile(sorted, 95), 4),
    p99Ms: roundTo(percentile(sorted, 99), 4),
    minMs: sorted.length > 0 ? roundTo(sorted[0], 4) : null,
    maxMs: sorted.length > 0 ? roundTo(sorted[sorted.length - 1], 4) : null,
    meanMs:
      sorted.length > 0 ? roundTo(sorted.reduce((sum, value) => sum + value, 0) / sorted.length, 4) : null,
    samples: sorted.length
  };
}

async function loadTimed({ server, workload, concurrency, round, agent, durationMs }) {
  const startedAt = performance.now();
  const deadline = startedAt + durationMs;
  const latencies = [];
  let requests = 0;
  let httpErrors = 0;
  let networkErrors = 0;
  let seq = 0;

  const worker = async () => {
    for (;;) {
      if (performance.now() >= deadline) return;
      const current = seq;
      seq += 1;
      const result = await issueRequest(server, workload, current, concurrency, round, agent, null);
      if (!result) continue;
      latencies.push(result.latencyMs);
      if (result.error) networkErrors += 1;
      else {
        requests += 1;
        if (!result.ok) httpErrors += 1;
      }
    }
  };

  await Promise.all(Array.from({ length: concurrency }, worker));
  return buildMetrics({
    latencies,
    requests,
    httpErrors,
    networkErrors,
    elapsedMs: performance.now() - startedAt
  });
}

async function loadFixed({ server, workload, concurrency, round, agent, count, queue }) {
  const startedAt = performance.now();
  const latencies = [];
  let requests = 0;
  let httpErrors = 0;
  let networkErrors = 0;
  let seq = 0;
  let remaining = count;

  const worker = async () => {
    for (;;) {
      if (remaining <= 0) return;
      remaining -= 1;
      const current = seq;
      seq += 1;
      const result = await issueRequest(
        server,
        workload,
        current,
        concurrency,
        round,
        agent,
        queue
      );
      if (!result) continue;
      latencies.push(result.latencyMs);
      if (result.error) networkErrors += 1;
      else {
        requests += 1;
        if (!result.ok) httpErrors += 1;
      }
    }
  };

  await Promise.all(Array.from({ length: concurrency }, worker));
  return buildMetrics({
    latencies,
    requests,
    httpErrors,
    networkErrors,
    elapsedMs: performance.now() - startedAt
  });
}

async function runCell({ server, workload, concurrency, round, cfg }) {
  const agent = makeAgent(concurrency);
  try {
    let queue = null;
    if (workload.id === 'delete') {
      const needed = cfg.deleteWarmup + cfg.deleteCount;
      const existing = server.deleteQueues.get(deletePoolKey(round, concurrency));
      queue = existing && existing.length >= needed
        ? existing
        : await createDeletePool(server, round, concurrency, needed);
    }

    let warmup;
    if (workload.timed) {
      warmup = await loadTimed({
        server,
        workload,
        concurrency,
        round,
        agent,
        durationMs: cfg.warmupMs
      });
    } else {
      warmup = await loadFixed({
        server,
        workload,
        concurrency,
        round,
        agent,
        count: Math.min(cfg.deleteWarmup, queue.length),
        queue
      });
    }

    const metrics = workload.timed
      ? await loadTimed({
          server,
          workload,
          concurrency,
          round,
          agent,
          durationMs: cfg.durationMs
        })
      : await loadFixed({
          server,
          workload,
          concurrency,
          round,
          agent,
          count: Math.min(cfg.deleteCount, queue.length),
          queue
        });

    return {
      metrics,
      warmup: {
        requests: warmup.requests,
        httpErrors: warmup.httpErrors,
        networkErrors: warmup.networkErrors,
        elapsedMs: warmup.elapsedMs
      }
    };
  } finally {
    agent.destroy();
  }
}

// ---------------------------------------------------------------------------
// Rounds
// ---------------------------------------------------------------------------

async function runRound(roundIndex, cfg, ports, versions) {
  const round = roundIndex + 1;
  const roundDir = path.join(tempRoot, `round-${round}`);
  const dirs = {
    go: {
      data: path.join(roundDir, 'go/data'),
      cwd: path.join(roundDir, 'go/cwd'),
      log: path.join(roundDir, 'go/server.log')
    },
    rust: {
      data: path.join(roundDir, 'rust/data'),
      cwd: path.join(roundDir, 'rust/cwd'),
      log: path.join(roundDir, 'rust/server.log')
    }
  };
  for (const dir of Object.values(dirs)) {
    fs.mkdirSync(dir.data, { recursive: true });
    fs.mkdirSync(dir.cwd, { recursive: true });
  }

  const goServer = {
    id: 'go',
    label: 'Go PocketBase',
    hostname: '127.0.0.1',
    port: ports.go,
    token: null,
    patchIds: [],
    deleteQueues: new Map()
  };
  const rustServer = {
    id: 'rust',
    label: 'Ferrobase',
    hostname: '127.0.0.1',
    port: ports.rust,
    token: null,
    patchIds: [],
    deleteQueues: new Map()
  };
  const servers = { go: goServer, rust: rustServer };

  log(`round ${round}/${cfg.rounds}: fresh data dirs under ${roundDir}`);
  seedSuperuser('Go PocketBase', GO_BIN, true, dirs.go.data);
  seedSuperuser('Ferrobase', RUST_BIN, false, dirs.rust.data);

  const goChild = startServer(
    'Go PocketBase',
    GO_BIN,
    ['serve', `--http=127.0.0.1:${ports.go}`, `--dir=${dirs.go.data}`],
    dirs.go.cwd,
    dirs.go.log
  );
  const rustChild = startServer(
    'Ferrobase',
    RUST_BIN,
    ['serve', '--http', `127.0.0.1:${ports.rust}`, '--dir', dirs.rust.data],
    dirs.rust.cwd,
    dirs.rust.log
  );

  const roundStartedAt = new Date().toISOString();
  try {
    await Promise.all([
      waitForHealth('Go PocketBase', goServer, goChild, cfg),
      waitForHealth('Ferrobase', rustServer, rustChild, cfg)
    ]);
    log(`round ${round}: both servers healthy at 127.0.0.1:${ports.go} / :${ports.rust}`);

    await Promise.all([setupServer(goServer, cfg), setupServer(rustServer, cfg)]);
    log(
      `round ${round}: seeded ${cfg.seedRecords} read records, ` +
        `${cfg.patchPool} update records and 3 collections per server`
    );

    const sizesAfterSetup = { go: dirSize(dirs.go.data), rust: dirSize(dirs.rust.data) };

    const cells = [];
    let orderIndex = 0;
    for (const concurrency of cfg.concurrencies) {
      for (const workload of activeWorkloads(cfg)) {
        const order = (roundIndex + orderIndex) % 2 === 0 ? ['go', 'rust'] : ['rust', 'go'];
        orderIndex += 1;
        for (const serverId of order) {
          const server = servers[serverId];
          const cell = await runCell({ server, workload, concurrency, round, cfg });
          if (goChild.exitCode !== null || rustChild.exitCode !== null) {
            fatal('a server process exited during benchmarking');
          }
          cells.push({
            round,
            server: serverId,
            concurrency,
            workload: workload.id,
            workloadLabel: workload.label,
            metrics: cell.metrics,
            warmup: cell.warmup
          });
          const rate = cell.metrics.rps === null ? 'n/a' : cell.metrics.rps.toFixed(0);
          log(
            `round ${round} c=${concurrency} ${workload.id.padEnd(11)} ${serverId.padEnd(4)} ` +
              `${rate.padStart(8)} req/s  p95=${cell.metrics.p95Ms ?? 'n/a'}ms  ` +
              `errors=${cell.metrics.errors}`
          );
        }
      }
    }

    const roundEndedAt = new Date().toISOString();
    await Promise.all([stopServer(goChild), stopServer(rustChild)]);

    const sizesFinal = { go: dirSize(dirs.go.data), rust: dirSize(dirs.rust.data) };

    if (!cfg.keep) fs.rmSync(roundDir, { recursive: true, force: true });

    return {
      round,
      startedAt: roundStartedAt,
      endedAt: roundEndedAt,
      hosts: {
        go: {
          port: ports.go,
          baseUrl: `http://127.0.0.1:${ports.go}`,
          dataDir: dirs.go.data,
          binaryVersion: versions.go.binaryVersion,
          dataDirBytesAfterSetup: sizesAfterSetup.go,
          dataDirBytesFinal: sizesFinal.go
        },
        rust: {
          port: ports.rust,
          baseUrl: `http://127.0.0.1:${ports.rust}`,
          dataDir: dirs.rust.data,
          binaryVersion: versions.rust.binaryVersion,
          dataDirBytesAfterSetup: sizesAfterSetup.rust,
          dataDirBytesFinal: sizesFinal.rust
        }
      },
      cells
    };
  } catch (error) {
    tailLog('Go PocketBase', dirs.go.log);
    tailLog('Ferrobase', dirs.rust.log);
    throw error;
  } finally {
    await Promise.all([stopServer(goChild), stopServer(rustChild)]);
  }
}

// ---------------------------------------------------------------------------
// Aggregation
// ---------------------------------------------------------------------------

function median(values) {
  if (values.length === 0) return null;
  const sorted = values.slice().sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  if (sorted.length % 2 === 1) return sorted[middle];
  return (sorted[middle - 1] + sorted[middle]) / 2;
}

function spread(values) {
  if (values.length === 0) return { min: null, max: null, absolute: null, relativePct: null };
  const min = Math.min(...values);
  const max = Math.max(...values);
  const med = median(values);
  return {
    min,
    max,
    absolute: max - min,
    relativePct: med > 0 ? roundTo(((max - min) / med) * 100, 2) : null
  };
}

function statBlock(values) {
  const clean = values.filter((value) => typeof value === 'number' && Number.isFinite(value));
  if (clean.length === 0) {
    return { median: null, min: null, max: null, relativeSpreadPct: null, values: [] };
  }
  const med = median(clean);
  const sp = spread(clean);
  return {
    median: roundTo(med, 2),
    min: roundTo(sp.min, 2),
    max: roundTo(sp.max, 2),
    relativeSpreadPct: sp.relativePct,
    values: clean
  };
}

function buildSummary(rounds, cfg) {
  const groups = new Map();
  for (const round of rounds) {
    for (const cell of round.cells) {
      const key = `${cell.concurrency}|${cell.workload}|${cell.server}`;
      if (!groups.has(key)) {
        groups.set(key, {
          concurrency: cell.concurrency,
          workload: cell.workload,
          workloadLabel: cell.workloadLabel,
          server: cell.server,
          rounds: []
        });
      }
      groups.get(key).rounds.push({
        round: cell.round,
        rps: cell.metrics.rps,
        p50Ms: cell.metrics.p50Ms,
        p95Ms: cell.metrics.p95Ms,
        p99Ms: cell.metrics.p99Ms,
        requests: cell.metrics.requests,
        errors: cell.metrics.errors,
        httpErrors: cell.metrics.httpErrors,
        networkErrors: cell.metrics.networkErrors,
        samples: cell.metrics.samples,
        elapsedMs: cell.metrics.elapsedMs
      });
    }
  }

  const rows = [];
  for (const concurrency of cfg.concurrencies) {
    for (const workload of activeWorkloads(cfg)) {
      for (const server of ['go', 'rust']) {
        const group = groups.get(`${concurrency}|${workload.id}|${server}`);
        if (!group) continue;
        const ordered = group.rounds.slice().sort((a, b) => a.round - b.round);
        const totals = ordered.reduce(
          (acc, item) => {
            acc.requests += item.requests;
            acc.errors += item.errors;
            acc.httpErrors += item.httpErrors;
            acc.networkErrors += item.networkErrors;
            return acc;
          },
          { requests: 0, errors: 0, httpErrors: 0, networkErrors: 0 }
        );
        rows.push({
          concurrency,
          workload: workload.id,
          workloadLabel: workload.label,
          server,
          rounds: ordered.length,
          rps: statBlock(ordered.map((item) => item.rps)),
          p50Ms: statBlock(ordered.map((item) => item.p50Ms)),
          p95Ms: statBlock(ordered.map((item) => item.p95Ms)),
          p99Ms: statBlock(ordered.map((item) => item.p99Ms)),
          requestsTotal: totals.requests,
          errorsTotal: totals.errors,
          httpErrorsTotal: totals.httpErrors,
          networkErrorsTotal: totals.networkErrors,
          errorRate:
            totals.requests + totals.networkErrors > 0
              ? roundTo(totals.errors / (totals.requests + totals.networkErrors), 6)
              : 0,
          perRound: ordered
        });
      }
    }
  }

  const comparisons = [];
  for (const concurrency of cfg.concurrencies) {
    for (const workload of activeWorkloads(cfg)) {
      const go = rows.find(
        (row) => row.concurrency === concurrency && row.workload === workload.id && row.server === 'go'
      );
      const rust = rows.find(
        (row) => row.concurrency === concurrency && row.workload === workload.id && row.server === 'rust'
      );
      if (!go || !rust) continue;
      const goByRound = new Map(go.perRound.map((item) => [item.round, item]));
      const rustByRound = new Map(rust.perRound.map((item) => [item.round, item]));
      const perRoundRatios = [];
      let rustFaster = 0;
      let goFaster = 0;
      let paired = 0;
      for (const [round, goItem] of goByRound) {
        const rustItem = rustByRound.get(round);
        if (!rustItem) continue;
        if (goItem.rps > 0 && rustItem.rps > 0) {
          paired += 1;
          const ratio = roundTo(rustItem.rps / goItem.rps, 4);
          perRoundRatios.push({
            round,
            goRps: goItem.rps,
            rustRps: rustItem.rps,
            ratio
          });
          if (ratio > 1.02) rustFaster += 1;
          if (ratio < 0.98) goFaster += 1;
        }
      }
      const ratioValues = perRoundRatios.map((item) => item.ratio);
      const ratioSpreadPct =
        ratioValues.length > 0 && median(ratioValues) > 0
          ? roundTo(
              ((Math.max(...ratioValues) - Math.min(...ratioValues)) / median(ratioValues)) * 100,
              2
            )
          : null;
      comparisons.push({
        concurrency,
        workload: workload.id,
        workloadLabel: workload.label,
        goMedianRps: go.rps.median,
        rustMedianRps: rust.rps.median,
        ratioRustOverGo:
          go.rps.median > 0 && rust.rps.median !== null
            ? roundTo(rust.rps.median / go.rps.median, 3)
            : null,
        medianPairedRatio: ratioValues.length > 0 ? roundTo(median(ratioValues), 3) : null,
        minPairedRatio: ratioValues.length > 0 ? roundTo(Math.min(...ratioValues), 3) : null,
        maxPairedRatio: ratioValues.length > 0 ? roundTo(Math.max(...ratioValues), 3) : null,
        pairedRatioSpreadPct: ratioSpreadPct,
        pairedRounds: paired,
        rustFasterRounds: rustFaster,
        goFasterRounds: goFaster,
        perRoundRatios,
        direction:
          paired === 0
            ? 'n/a'
            : rustFaster === paired
              ? `Rust faster in ${rustFaster}/${paired} rounds`
              : goFaster === paired
                ? `Go faster in ${goFaster}/${paired} rounds`
                : `mixed (Rust faster ${rustFaster}/${paired}, Go faster ${goFaster}/${paired})`
      });
    }
  }

  return { groups: rows, comparisons };
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

function fmtNumber(value, digits = 0) {
  if (value === null || value === undefined || !Number.isFinite(value)) return 'n/a';
  return value.toLocaleString('en-US', {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits
  });
}

function fmtBytes(bytes) {
  if (bytes === null || bytes === undefined) return 'n/a';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(2)} MiB`;
  return `${(bytes / 1024 ** 3).toFixed(2)} GiB`;
}

function fmtPct(value, digits = 2) {
  if (value === null || value === undefined || !Number.isFinite(value)) return 'n/a';
  return `${(value * 100).toFixed(digits)}%`;
}

function markdownTable(headers, rows) {
  const lines = [];
  lines.push(`| ${headers.join(' | ')} |`);
  lines.push(`| ${headers.map(() => '---').join(' | ')} |`);
  for (const row of rows) lines.push(`| ${row.join(' | ')} |`);
  return lines.join('\n');
}

function renderMarkdown(doc, jsonRelativePath) {
  const lines = [];
  const cfg = doc.config;
  const envInfo = doc.environment;

  lines.push('# Rust Ferrobase vs Go PocketBase benchmark');
  lines.push('');
  lines.push(
    'Identical HTTP workloads, keep-alive, separate fresh data dirs, loopback only. ' +
      'The harness alternates which server runs first cell-by-cell and repeats every ' +
      `measurement for ${cfg.rounds} rounds.`
  );
  lines.push('');
  lines.push(`- Generated: ${doc.generatedAt} (${envInfo.timezone})`);
  lines.push(
    `- Command: \`${doc.command.display}\`` +
      (doc.command.npmScript ? ` (npm: \`${doc.command.npmScript}\`)` : '')
  );
  lines.push(`- Working directory: \`${doc.command.cwd}\``);
  if (doc.git) {
    lines.push(
      `- Harness commit: \`${doc.git.head}\` on \`${doc.git.branch}\`` +
        (doc.git.describe ? ` (\`${doc.git.describe}\`)` : '') +
        (doc.git.dirty ? ' — working tree dirty at measurement (results not yet committed)' : '')
    );
  }
  lines.push(
    `- Host: ${envInfo.osName} / ${envInfo.arch}, ${envInfo.cpuModel}, ` +
      `${envInfo.cpuCores} logical cores, ${envInfo.totalMemGiB} GiB RAM`
  );
  lines.push(`- Node.js: ${envInfo.nodeVersion}`);
  if (envInfo.loadavgStart) {
    lines.push(
      `- Load average (1/5/15 min): start ${envInfo.loadavgStart
        .map((value) => value.toFixed(2))
        .join(' / ')}, end ${envInfo.loadavgEnd
        .map((value) => value.toFixed(2))
        .join(' / ')}`
    );
  }
  lines.push(`- Ports: Go 127.0.0.1:${doc.ports.go}, Rust 127.0.0.1:${doc.ports.rust}`);
  lines.push('');
  lines.push('## Servers');
  lines.push('');
  lines.push(
    markdownTable(
      ['Role', 'Binary', 'Self-reported version', 'Source / SHA-256'],
      [
        [
          'Go PocketBase (oracle)',
          `\`${doc.binaries.go.path}\``,
          doc.binaries.go.binaryVersion ? `\`${doc.binaries.go.binaryVersion}\`` : 'n/a',
          doc.binaries.go.sourceDescribe
            ? `\`${doc.binaries.go.sourceDescribe}\` / \`${doc.binaries.go.sha256.slice(0, 16)}…\``
            : `\`${doc.binaries.go.sha256.slice(0, 16)}…\``
        ],
        [
          'Rust Ferrobase',
          `\`${doc.binaries.rust.path}\``,
          doc.binaries.rust.binaryVersion ? `\`${doc.binaries.rust.binaryVersion}\`` : 'n/a',
          doc.binaries.rust.sourceDescribe
            ? `\`${doc.binaries.rust.sourceDescribe}\` / \`${doc.binaries.rust.sha256.slice(0, 16)}…\``
            : `\`${doc.binaries.rust.sha256.slice(0, 16)}…\``
        ]
      ]
    )
  );
  lines.push('');
  lines.push('## Configuration');
  lines.push('');
  lines.push(
    markdownTable(
      ['Setting', 'Value'],
      [
        ['Rounds', String(cfg.rounds)],
        ['Concurrency levels', cfg.concurrencies.join(', ')],
        ['Measured duration (timed cells)', `${cfg.durationMs} ms`],
        ['Warmup duration (timed cells)', `${cfg.warmupMs} ms`],
        ['Read collection records', String(cfg.seedRecords)],
        ['Update pool records', String(cfg.patchPool)],
        ['Delete workload', cfg.deleteEnabled ? `${cfg.deleteCount} deletes (+${cfg.deleteWarmup} warmup)` : 'disabled'],
        ['HTTP keep-alive', 'yes (node:http Agent, maxSockets = concurrency)'],
        ['Authentication', `superuser ${doc.binaries.superuserEmail} (Bearer token, same for both)`],
        ['Request timeout', `${cfg.requestTimeoutMs} ms`],
        ['Raw JSON', `\`${jsonRelativePath}\``]
      ]
    )
  );
  lines.push('');
  lines.push('## Method');
  lines.push('');
  lines.push(
    [
      '- Each round starts both servers on brand-new temporary data dirs (one dir per server), binds them to `127.0.0.1`, and waits for `/api/health`.',
      '- Both servers get the same superuser, the same three base collections, the same 500 read records and the same 200 update records, all created over the public REST API.',
      '- The read collection is immutable during the run; create/update/delete use separate collections so read numbers are not polluted.',
      '- Workloads: `GET /api/health`; `GET .../records?perPage=50`; `GET .../records?perPage=50&filter=(category=\'alpha\')&sort=-score`; `POST` create; `PATCH` update (rotating seeded ids); `DELETE` (fresh pool + 20 warmup deletes, 300 measured deletes).',
      '- Every timed cell runs a warmup and then a fixed-duration measurement. Delete is fixed-count, so its req/s is `deletes / elapsed`.',
      '- Server order alternates per cell (`(round + cellIndex) % 2`), so neither server always runs on the warmer machine/cache state.',
      '- Reported `req/s` counts completed HTTP responses; `errors` counts non-2xx responses plus network/timeout errors. Percentiles use completed HTTP responses.',
      `- Headline values are medians across ${cfg.rounds} rounds; spread is max−min of the per-round values. A single run is not evidence of a winner.`
    ].join('\n')
  );
  lines.push('');
  lines.push('## Results');
  lines.push('');
  lines.push(
    'Each row aggregates the same cell across rounds. `Spread` is the absolute min–max range of the per-round req/s values; `±%` is (max−min)/median.'
  );
  lines.push('');

  for (const concurrency of cfg.concurrencies) {
    lines.push(`### Concurrency ${concurrency}`);
    lines.push('');
    const tableRows = [];
    for (const workload of activeWorkloads(cfg)) {
      for (const server of ['go', 'rust']) {
        const row = doc.summary.groups.find(
          (item) =>
            item.concurrency === concurrency &&
            item.workload === workload.id &&
            item.server === server
        );
        if (!row) continue;
        const label = server === 'go' ? 'Go PocketBase' : 'Rust Ferrobase';
        tableRows.push([
          workload.label,
          label,
          fmtNumber(row.rps.median, 0),
          row.rps.min === null ? 'n/a' : `${fmtNumber(row.rps.min, 0)}–${fmtNumber(row.rps.max, 0)}`,
          row.rps.relativeSpreadPct === null ? 'n/a' : `${fmtNumber(row.rps.relativeSpreadPct, 1)}%`,
          `${fmtNumber(row.p50Ms.median, 3)}`,
          `${fmtNumber(row.p95Ms.median, 3)}`,
          `${fmtNumber(row.p99Ms.median, 3)}`,
          `${fmtNumber(row.errorsTotal, 0)} (${fmtPct(row.errorRate)})`,
          fmtNumber(row.requestsTotal, 0)
        ]);
      }
    }
    lines.push(
      markdownTable(
        [
          'Workload',
          'Server',
          'Median req/s',
          'Spread (min–max)',
          '±%',
          'p50 ms',
          'p95 ms',
          'p99 ms',
          'Errors',
          'Samples'
        ],
        tableRows
      )
    );
    lines.push('');
  }

  lines.push('### Paired comparison');
  lines.push('');
  lines.push(
    markdownTable(
      [
        'Conc.',
        'Workload',
        'Go median req/s',
        'Rust median req/s',
        'Median paired ratio (Rust/Go)',
        'Ratio range',
        'Direction across rounds'
      ],
      doc.summary.comparisons.map((item) => [
        String(item.concurrency),
        item.workloadLabel,
        fmtNumber(item.goMedianRps, 0),
        fmtNumber(item.rustMedianRps, 0),
        item.medianPairedRatio === null ? 'n/a' : `${item.medianPairedRatio.toFixed(2)}×`,
        item.minPairedRatio === null
          ? 'n/a'
          : `${item.minPairedRatio.toFixed(2)}–${item.maxPairedRatio.toFixed(2)}`,
        item.direction
      ])
    )
  );
  lines.push('');
  lines.push(
    'The ratio column is the median of the **per-round paired ratios** (Rust req/s ÷ Go req/s ' +
      'measured back-to-back in the same round), not the ratio of the two medians. Pairing cancels ' +
      'machine-wide drift between rounds; the range shows how stable the ratio is. A ratio above 1 ' +
      'means Ferrobase handled more requests per second; direction counts rounds outside the ±2% band. ' +
      `Only a direction that is consistent in all ${cfg.rounds} rounds should be read as a signal; ` +
      'otherwise the difference is within run-to-run noise.'
  );
  lines.push('');

  lines.push('<details>');
  lines.push('<summary>Per-round paired ratios</summary>');
  lines.push('');
  const pairRows = [];
  for (const item of doc.summary.comparisons) {
    for (const pair of item.perRoundRatios) {
      pairRows.push([
        String(pair.round),
        String(item.concurrency),
        item.workloadLabel,
        fmtNumber(pair.goRps, 0),
        fmtNumber(pair.rustRps, 0),
        `${pair.ratio.toFixed(3)}×`,
        pair.ratio > 1.02 ? 'Rust' : pair.ratio < 0.98 ? 'Go' : 'tie'
      ]);
    }
  }
  lines.push(
    markdownTable(
      ['Round', 'Conc.', 'Workload', 'Go req/s', 'Rust req/s', 'Rust/Go', 'Faster'],
      pairRows
    )
  );
  lines.push('');
  lines.push('</details>');
  lines.push('');

  lines.push('<details>');
  lines.push('<summary>Per-round raw results</summary>');
  lines.push('');
  const rawRows = [];
  for (const round of doc.rounds) {
    for (const cell of round.cells) {
      rawRows.push([
        String(cell.round),
        String(cell.concurrency),
        cell.workloadLabel,
        cell.server === 'go' ? 'Go' : 'Rust',
        fmtNumber(cell.metrics.rps, 0),
        fmtNumber(cell.metrics.p50Ms, 3),
        fmtNumber(cell.metrics.p95Ms, 3),
        fmtNumber(cell.metrics.p99Ms, 3),
        `${fmtNumber(cell.metrics.errors, 0)} (${fmtPct(cell.metrics.errorRate)})`,
        fmtNumber(cell.metrics.elapsedMs, 0)
      ]);
    }
  }
  lines.push(
    markdownTable(
      ['Round', 'Conc.', 'Workload', 'Server', 'req/s', 'p50 ms', 'p95 ms', 'p99 ms', 'Errors', 'Elapsed ms'],
      rawRows
    )
  );
  lines.push('');
  lines.push('</details>');
  lines.push('');

  lines.push('## Data directories');
  lines.push('');
  const dataRows = [];
  for (const round of doc.rounds) {
    dataRows.push([
      String(round.round),
      `Go: ${fmtBytes(round.hosts.go.dataDirBytesAfterSetup)} → ${fmtBytes(round.hosts.go.dataDirBytesFinal)}`,
      `Rust: ${fmtBytes(round.hosts.rust.dataDirBytesAfterSetup)} → ${fmtBytes(round.hosts.rust.dataDirBytesFinal)}`
    ]);
  }
  lines.push(markdownTable(['Round', 'Go data dir (after seed → final)', 'Rust data dir (after seed → final)'], dataRows));
  lines.push('');

  lines.push('## Caveats');
  lines.push('');
  lines.push(
    [
      '- Loopback HTTP only: no TLS, no reverse proxy, no network latency. Results measure server + local SQLite work, plus the Node.js client.',
      '- Both servers run with their default request logging/settings. The harness does not tune either one.',
      '- The Node.js client is a single process; at high concurrency it can become the bottleneck and compress differences.',
      '- Rounds run sequentially on one machine, so thermal/frequency drift and background load remain possible. Alternating order and reporting spread mitigate, but do not eliminate, that bias.',
      '- Percentiles are nearest-rank over the requests completed in the measured window; delete cells are fixed-count and therefore shorter at low latency.',
      '- The collections intentionally omit `created`/`updated` autodate fields (PocketBase rejects `sort=-created` without them); sorting uses the numeric `score` field.',
      '- Use at least three rounds before drawing conclusions. This file reports medians and spread rather than a single-run winner.'
    ].join('\n')
  );
  lines.push('');

  return `${lines.join('\n')}\n`;
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

function registerCleanup(cfg) {
  const shutdown = async (code) => {
    await stopAllChildren();
    if (tempRoot && !cfg.keep) fs.rmSync(tempRoot, { recursive: true, force: true });
    process.exit(code);
  };
  process.on('SIGINT', () => void shutdown(130));
  process.on('SIGTERM', () => void shutdown(143));
}

async function main(cfg) {
  if (NODE_MAJOR < 22) fatal(`Node.js >= 22 is required (running ${process.version})`);

  registerCleanup(cfg);
  requestTimeoutMs = cfg.requestTimeoutMs;

  log(
    `config: rounds=${cfg.rounds} concurrency=${cfg.concurrencies.join(',')} ` +
      `duration=${cfg.durationMs}ms warmup=${cfg.warmupMs}ms ` +
      `records=${cfg.seedRecords} patchPool=${cfg.patchPool} ` +
      `delete=${cfg.deleteEnabled ? cfg.deleteCount : 'off'}`
  );

  ensureBinaries(cfg);
  const versions = probeServerVersions();

  const [goBinHash, rustBinHash] = await Promise.all([sha256File(GO_BIN), sha256File(RUST_BIN)]);
  const [goPort, rustPort] = [
    await resolveFreePort(cfg.goPort, 'Go', null),
    await resolveFreePort(cfg.rustPort, 'Rust', null)
  ];
  const ports = { go: goPort, rust: rustPort };

  tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-bench.'));
  log(`temporary data root: ${tempRoot}`);

  const startedAt = new Date();
  const environment = environmentInfo();
  environment.loadavgStart = os.loadavg();
  const rounds = [];
  for (let index = 0; index < cfg.rounds; index += 1) {
    rounds.push(await runRound(index, cfg, ports, versions));
  }
  const endedAt = new Date();
  environment.loadavgEnd = os.loadavg();

  const summary = buildSummary(rounds, cfg);
  const repo = gitInfo();
  const doc = {
    schema: 1,
    tool: 'tools/bench/compare.mjs',
    generatedAt: endedAt.toISOString(),
    run: {
      startedAt: startedAt.toISOString(),
      endedAt: endedAt.toISOString(),
      durationSec: Number(((endedAt - startedAt) / 1000).toFixed(1))
    },
    command: {
      display: requestedCommand(),
      npmScript: npmCommand(),
      cwd: process.cwd()
    },
    git: repo,
    environment,
    config: {
      rounds: cfg.rounds,
      concurrencies: cfg.concurrencies,
      durationMs: cfg.durationMs,
      warmupMs: cfg.warmupMs,
      seedRecords: cfg.seedRecords,
      patchPool: cfg.patchPool,
      deleteEnabled: cfg.deleteEnabled,
      deleteCount: cfg.deleteEnabled ? cfg.deleteCount : 0,
      deleteWarmup: cfg.deleteWarmup,
      requestTimeoutMs: cfg.requestTimeoutMs,
      healthTimeoutSec: cfg.healthTimeoutSec,
      collectionSchema: collectionDefinition(READ_COLLECTION)
    },
    binaries: {
      go: {
        path: fs.realpathSync(GO_BIN),
        pathAsInvoked: GO_BIN,
        binaryVersion: versions.go.binaryVersion,
        sourceDescribe: versions.go.source ? versions.go.source.describe : null,
        sourceCommit: versions.go.source ? versions.go.source.commit : null,
        sourceRoot: versions.go.source ? versions.go.source.root : null,
        sizeBytes: fs.statSync(GO_BIN).size,
        sha256: goBinHash
      },
      rust: {
        path: fs.realpathSync(RUST_BIN),
        pathAsInvoked: RUST_BIN,
        binaryVersion: versions.rust.binaryVersion,
        sourceDescribe: repo ? repo.describe : null,
        sourceCommit: repo ? repo.head : null,
        sizeBytes: fs.statSync(RUST_BIN).size,
        sha256: rustBinHash
      },
      superuserEmail: SU_EMAIL
    },
    ports,
    rounds,
    summary
  };

  const outDir = path.dirname(cfg.out);
  fs.mkdirSync(outDir, { recursive: true });
  const jsonPath = `${cfg.out}.json`;
  const mdPath = `${cfg.out}.md`;
  fs.writeFileSync(jsonPath, `${JSON.stringify(doc, null, 2)}\n`);
  fs.writeFileSync(mdPath, renderMarkdown(doc, path.relative(ROOT, jsonPath)));

  log(`wrote ${jsonPath}`);
  log(`wrote ${mdPath}`);
  log('');
  log(
    markdownTable(
      ['Conc.', 'Workload', 'Go median req/s', 'Rust median req/s', 'Paired ratio', 'Direction'],
      summary.comparisons.map((item) => [
        String(item.concurrency),
        item.workload,
        fmtNumber(item.goMedianRps, 0),
        fmtNumber(item.rustMedianRps, 0),
        item.medianPairedRatio === null ? 'n/a' : `${item.medianPairedRatio.toFixed(2)}x`,
        item.direction
      ])
    )
  );

  const failures = rounds
    .flatMap((round) => round.cells)
    .reduce((sum, cell) => sum + cell.metrics.errors, 0);
  if (failures > 0) {
    warn(`${failures} request(s) failed during measurement; they are recorded in the results`);
    if (cfg.strict) {
      process.exitCode = 1;
      warn('--strict: failing because at least one request failed');
    }
  }
}

let cfgForCleanup = null;
try {
  cfgForCleanup = parseArgs(process.argv.slice(2));
  await main(cfgForCleanup);
} catch (error) {
  if (error instanceof FatalError) {
    console.error(`error: ${error.message}`);
  } else {
    console.error(error);
  }
  process.exitCode = 1;
} finally {
  await stopAllChildren();
  if (tempRoot && !(cfgForCleanup && cfgForCleanup.keep)) {
    fs.rmSync(tempRoot, { recursive: true, force: true });
  }
}