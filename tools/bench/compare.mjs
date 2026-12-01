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
 *     keep-alive: health, warm list, filtered+sorted list, create, update,
 *     multipart file upload and (optionally) delete,
 *  4. repeats every cell for several rounds while alternating which server
 *     runs first, and reports per-round raw numbers, medians and spread,
 *  5. optionally measures peak RSS / WAL size over a sustained soak and, when
 *     `--go-url`/`--rust-url` are given, runs the same workloads against
 *     already-running (remote or TLS) servers instead of spawning binaries.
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
 *   npm run bench:compare -- --seed-records 10000 --rounds 1 --out /tmp/bench-10k
 *   node tools/bench/compare.mjs --soak-seconds 600 --only list,upload
 *   node tools/bench/compare.mjs --go-url http://10.0.0.5:8090 --rust-url https://10.0.0.6:8443 --insecure
 *
 * Environment:
 *   GO_BIN, RUST_BIN, PB_ROOT, SKIP_BUILD,
 *   BENCH_ROUNDS, BENCH_CONCURRENCY, BENCH_DURATION_MS, BENCH_WARMUP_MS,
 *   BENCH_SEED_RECORDS, BENCH_SEED, BENCH_SEED_BATCH, BENCH_SEED_CONCURRENCY,
 *   BENCH_PATCH_POOL, BENCH_DELETE_COUNT, BENCH_DELETE, BENCH_ONLY,
 *   BENCH_UPLOAD_BYTES, BENCH_SOAK_SECONDS, BENCH_SAMPLE_MS,
 *   BENCH_OUT, BENCH_GO_PORT, BENCH_RUST_PORT, BENCH_GO_URL, BENCH_RUST_URL,
 *   BENCH_TLS_INSECURE, BENCH_SU_EMAIL, BENCH_SU_PASSWORD, KEEP.
 *
 * The harness never touches production Rust code and never downloads anything.
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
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
const UPLOAD_COLLECTION = 'bench_upload';
const COLLECTIONS = [READ_COLLECTION, WRITE_COLLECTION, UPDATE_COLLECTION, UPLOAD_COLLECTION];

const CATEGORIES = ['alpha', 'beta', 'gamma'];
const UPLOAD_MAX_BYTES = 1_048_576;

/**
 * Latency histogram used instead of an unbounded per-request array when the
 * run is long enough that retaining every sample could exhaust memory (soak
 * mode). Values are milliseconds; the last bucket is open-ended. Mirrors the
 * bucket list in tools/soak/soak.mjs, scaled to milliseconds.
 */
const LATENCY_BUCKETS_MS = [
  0.5, 1, 1.5, 2, 3, 4, 5, 7.5, 10, 15, 20, 30, 40, 50, 75, 100, 150, 200,
  300, 400, 500, 750, 1000, 1500, 2000, 3000, 5000, 7500, 10000, 15000,
  30000, 60000, 120000
];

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

const WORKLOAD_IDS = ['health', 'list', 'filter_sort', 'create', 'update', 'upload', 'delete'];

function parseOnly(raw) {
  const values = String(raw)
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean);
  const unknown = values.filter((value) => !WORKLOAD_IDS.includes(value));
  if (unknown.length > 0) {
    fatal(`unknown --only workload(s): ${unknown.join(', ')} (known: ${WORKLOAD_IDS.join(', ')})`);
  }
  return [...new Set(values)];
}

/**
 * An externally managed server endpoint. Trailing slashes and a path prefix
 * are rejected so that the workload paths stay authoritative; the scheme
 * selects node:http or node:https.
 */
function parseBaseUrl(raw, label) {
  let url;
  try {
    url = new URL(raw);
  } catch {
    fatal(`${label} must be an absolute http(s) URL (got ${JSON.stringify(raw)})`);
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    fatal(`${label} must use http:// or https:// (got ${url.protocol})`);
  }
  if (url.pathname && url.pathname !== '/' && url.pathname !== '') {
    fatal(`${label} must not contain a path prefix (got ${url.pathname})`);
  }
  if (url.search || url.hash) fatal(`${label} must not contain a query or fragment`);
  const port = url.port ? Number(url.port) : url.protocol === 'https:' ? 443 : 80;
  return {
    baseUrl: `${url.protocol}//${url.hostname}:${port}`,
    hostname: url.hostname.replace(/^\[|\]$/g, ''),
    port,
    tls: url.protocol === 'https:'
  };
}

function parseArgs(argv) {
  const cfg = {
    rounds: positiveInt('BENCH_ROUNDS', env.BENCH_ROUNDS || 3),
    roundsExplicit: Boolean(env.BENCH_ROUNDS),
    concurrencies: parseConcurrencies(env.BENCH_CONCURRENCY || '1,8,32'),
    durationMs: positiveInt('BENCH_DURATION_MS', env.BENCH_DURATION_MS || 1200),
    warmupMs: positiveInt('BENCH_WARMUP_MS', env.BENCH_WARMUP_MS || 500, 0),
    seedRecords: positiveInt('BENCH_SEED_RECORDS', env.BENCH_SEED_RECORDS || 500),
    seed: env.BENCH_SEED === undefined || env.BENCH_SEED === '' ? null : String(env.BENCH_SEED),
    seedBatch: positiveInt('BENCH_SEED_BATCH', env.BENCH_SEED_BATCH || 2000),
    seedConcurrency: positiveInt('BENCH_SEED_CONCURRENCY', env.BENCH_SEED_CONCURRENCY || 16),
    patchPool: positiveInt('BENCH_PATCH_POOL', env.BENCH_PATCH_POOL || 200),
    deleteCount: positiveInt('BENCH_DELETE_COUNT', env.BENCH_DELETE_COUNT || 300),
    deleteWarmup: 20,
    deleteEnabled: env.BENCH_DELETE !== '0',
    uploadBytes: positiveInt('BENCH_UPLOAD_BYTES', env.BENCH_UPLOAD_BYTES || 1024),
    only: env.BENCH_ONLY ? parseOnly(env.BENCH_ONLY) : null,
    soakSeconds: env.BENCH_SOAK_SECONDS
      ? positiveInt('BENCH_SOAK_SECONDS', env.BENCH_SOAK_SECONDS)
      : null,
    sampleMs: env.BENCH_SAMPLE_MS ? positiveInt('BENCH_SAMPLE_MS', env.BENCH_SAMPLE_MS) : null,
    out: path.resolve(ROOT, env.BENCH_OUT || DEFAULT_OUT),
    keep: env.KEEP === '1',
    strict: false,
    healthTimeoutSec: positiveInt('HEALTH_TIMEOUT', env.HEALTH_TIMEOUT || 30),
    requestTimeoutMs: positiveInt('BENCH_REQUEST_TIMEOUT_MS', env.BENCH_REQUEST_TIMEOUT_MS || 3000),
    goPort: positiveInt('BENCH_GO_PORT', env.BENCH_GO_PORT || 18090, 0),
    rustPort: positiveInt('BENCH_RUST_PORT', env.BENCH_RUST_PORT || 18091, 0),
    goUrl: env.BENCH_GO_URL ? parseBaseUrl(env.BENCH_GO_URL, 'BENCH_GO_URL') : null,
    rustUrl: env.BENCH_RUST_URL ? parseBaseUrl(env.BENCH_RUST_URL, 'BENCH_RUST_URL') : null,
    tlsInsecure: env.BENCH_TLS_INSECURE === '1',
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
        cfg.roundsExplicit = true;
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
      case '--seed':
        cfg.seed = next();
        break;
      case '--seed-batch':
        cfg.seedBatch = positiveInt('--seed-batch', next());
        break;
      case '--seed-concurrency':
        cfg.seedConcurrency = positiveInt('--seed-concurrency', next());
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
      case '--upload-bytes':
        cfg.uploadBytes = positiveInt('--upload-bytes', next());
        break;
      case '--only':
        cfg.only = parseOnly(next());
        break;
      case '--soak-seconds':
        cfg.soakSeconds = positiveInt('--soak-seconds', next());
        break;
      case '--sample-ms':
        cfg.sampleMs = positiveInt('--sample-ms', next());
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
      case '--go-url':
        cfg.goUrl = parseBaseUrl(next(), '--go-url');
        break;
      case '--rust-url':
        cfg.rustUrl = parseBaseUrl(next(), '--rust-url');
        break;
      case '--insecure':
        cfg.tlsInsecure = true;
        break;
      default:
        fatal(`unknown argument: ${arg} (try --help)`);
    }
  }

  // A soak is a single long measurement per cell, not a repeated short one:
  // `--soak-seconds` therefore pins the measured window and defaults to one
  // round (an explicit --rounds still wins, which just repeats the soak).
  if (cfg.soakSeconds !== null) {
    cfg.durationMs = cfg.soakSeconds * 1000;
    if (!cfg.roundsExplicit) cfg.rounds = 1;
  }
  if (cfg.uploadBytes > UPLOAD_MAX_BYTES) {
    fatal(
      `--upload-bytes must be <= ${UPLOAD_MAX_BYTES} (the bench upload file field's maxSize)`
    );
  }
  // A long measured window (>= 60 s) is treated as a soak for memory bounding
  // and resource sampling even without --soak-seconds.
  cfg.resourceSampling = cfg.soakSeconds !== null || cfg.durationMs >= 60_000;
  cfg.boundedLatency = cfg.resourceSampling || cfg.durationMs >= 30_000;
  if (cfg.sampleMs === null) cfg.sampleMs = cfg.resourceSampling ? 1000 : 0;
  if (cfg.boundedLatency && cfg.durationMs >= 30_000) {
    log(
      `long measured window (${cfg.durationMs} ms): using bounded latency histograms ` +
        `and resource sampling every ${cfg.sampleMs} ms`
    );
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
  --seed VALUE        data seed embedded in record names/notes (default: unix seconds)
  --seed-batch N      records per bounded seeding batch (default 2000)
  --seed-concurrency N concurrent seeding requests per server (default 16)
  --patch-pool N      records rotated through by the update workload (default 200)
  --delete-count N    records deleted by the delete workload (default 300)
  --upload-bytes N    size of the multipart upload file (default 1024)
  --no-delete         skip the delete workload (enabled by default)
  --only LIST         run only these workloads: ${WORKLOAD_IDS.join(',')}
  --soak-seconds N    sustained single-round soak; sets --duration-ms and
                      samples RSS/WAL (implies bounded latency histograms)
  --sample-ms N       resource sampling interval (default 1000 in soak mode)
  --go-url URL        use an already-running Go PocketBase at URL (http/https)
  --rust-url URL      use an already-running Ferrobase at URL (http/https)
  --insecure          accept self-signed TLS certificates
  --out PATH          output base path without extension (default docs/bench/compare)
  --keep              keep per-round data dirs and server logs
  --strict            exit non-zero when any measured request fails
  --go-port N         preferred Go port (default 18090, shifted if busy)
  --rust-port N       preferred Rust port (default 18091, shifted if busy)

Environment: GO_BIN, RUST_BIN, PB_ROOT, SKIP_BUILD, KEEP, HEALTH_TIMEOUT,
BENCH_* equivalents of the options above (BENCH_GO_URL / BENCH_RUST_URL,
BENCH_TLS_INSECURE, BENCH_SEED, BENCH_SOAK_SECONDS, BENCH_SAMPLE_MS,
BENCH_SEED_BATCH, BENCH_SEED_CONCURRENCY, BENCH_UPLOAD_BYTES).`);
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

/** A server is managed locally unless its URL was supplied externally. */
function localServerNeeded(cfg) {
  return {
    go: !cfg.goUrl,
    rust: !cfg.rustUrl
  };
}

function ensureBinaries(cfg) {
  const local = localServerNeeded(cfg);
  if (!local.go && !local.rust) {
    log('both endpoints are external (--go-url/--rust-url); no local binaries needed');
    return;
  }

  if (local.go && !isExecutable(GO_BIN)) {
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

  if (local.rust) {
    if (cfg.skipBuild) {
      if (!isExecutable(RUST_BIN)) fatal(`Rust binary not found at ${RUST_BIN} and SKIP_BUILD=1`);
    } else {
      // Always rebuild: checking only for a missing binary silently benchmarks a
      // stale artifact after source changes (a stale 19:31 binary made a merged
      // DELETE improvement look like a 4x regression). Incremental release
      // builds are cheap when nothing changed.
      requireCmd('cargo', 'cargo is required to build ferrobase-cli');
      log('Building Ferrobase (cargo build --release -p ferrobase-cli)');
      const build = spawnSync('cargo', ['build', '--release', '-p', 'ferrobase-cli'], {
        cwd: ROOT,
        stdio: 'inherit'
      });
      if (build.status !== 0) fatal('cargo build --release -p ferrobase-cli failed');
      if (!isExecutable(RUST_BIN)) fatal(`release build did not produce ${RUST_BIN}`);
    }
  }
  if (local.go) log(`Go oracle:  ${GO_BIN}`);
  if (local.rust) log(`Ferrobase:  ${RUST_BIN}`);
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

function probeServerVersions(cfg) {
  const local = localServerNeeded(cfg);
  const goBinaryVersion = local.go ? runCapture(GO_BIN, ['--version']) : { status: 1, stdout: '' };
  const rustBinaryVersion = local.rust ? runCapture(RUST_BIN, ['--version']) : { status: 1, stdout: '' };
  const pbRoot = local.go ? pbRootPath() : null;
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

function serverModule(server) {
  return server.tls ? https : http;
}

function makeAgent(server, concurrency) {
  const Agent = serverModule(server).Agent;
  return new Agent({
    keepAlive: true,
    keepAliveMsecs: 1000,
    maxSockets: concurrency,
    maxFreeSockets: concurrency,
    ...(server.tls ? { rejectUnauthorized: !server.insecure } : {})
  });
}

/**
 * One HTTP request. Response bodies are drained (not parsed), so the measured
 * latency covers the complete response. `agent: false` opens a one-shot
 * connection, which is what setup/health requests use.
 *
 * `options.body` is JSON-encoded; `options.rawBody` (Buffer) is sent verbatim
 * with `options.contentType`, which is how the multipart upload workload is
 * measured without re-encoding per request.
 */
function httpCall(server, method, pathName, options = {}) {
  return new Promise((resolve) => {
    const started = performance.now();
    const headers = {};
    let payload = null;
    if (options.token) headers.Authorization = `Bearer ${options.token}`;
    if (options.rawBody !== undefined) {
      payload = options.rawBody;
      headers['Content-Type'] = options.contentType || 'application/octet-stream';
      headers['Content-Length'] = String(payload.length);
    } else if (options.body !== undefined) {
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
    const request = serverModule(server).request(
      {
        hostname: server.hostname,
        port: server.port,
        method,
        path: pathName,
        headers,
        agent: options.agent === undefined ? false : options.agent,
        ...(server.tls ? { rejectUnauthorized: !server.insecure } : {})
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
    if (options.rawBody !== undefined) {
      payload = options.rawBody;
      headers['Content-Type'] = options.contentType || 'application/octet-stream';
      headers['Content-Length'] = String(payload.length);
    } else if (options.body !== undefined) {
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
    const request = serverModule(server).request(
      {
        hostname: server.hostname,
        port: server.port,
        method,
        path: pathName,
        headers,
        agent: options.agent === undefined ? false : options.agent,
        ...(server.tls ? { rejectUnauthorized: !server.insecure } : {})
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
    if (child && (child.exitCode !== null || child.signalCode !== null)) {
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
  fatal(
    `${label} did not become healthy within ${cfg.healthTimeoutSec}s ` +
      `(${server.baseUrl}/api/health)`
  );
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

function recordBody(name, score, seed) {
  return {
    name,
    category: CATEGORIES[score % CATEGORIES.length],
    score,
    active: score % 2 === 0,
    note: seed === undefined ? `seed record ${name}` : `seed ${seed} record ${name}`
  };
}

function uploadFieldName() {
  return 'doc';
}

function collectionDefinition(name) {
  if (name === UPLOAD_COLLECTION) {
    return {
      name,
      type: 'base',
      fields: [
        { name: 'name', type: 'text' },
        { name: uploadFieldName(), type: 'file', maxSelect: 1, maxSize: UPLOAD_MAX_BYTES }
      ]
    };
  }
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

/**
 * Workload -> collection dependency. `--only` uses this to skip seeding (and
 * even creating) collections the run will not touch, which is what makes a
 * 100k-record run practical when only the upload path is under test.
 */
function requiredCollections(cfg) {
  const needed = new Set();
  for (const workload of activeWorkloads(cfg)) {
    if (workload.id === 'list' || workload.id === 'filter_sort') needed.add(READ_COLLECTION);
    if (workload.id === 'create' || workload.id === 'delete') needed.add(WRITE_COLLECTION);
    if (workload.id === 'update') needed.add(UPDATE_COLLECTION);
    if (workload.id === 'upload') needed.add(UPLOAD_COLLECTION);
  }
  return COLLECTIONS.filter((name) => needed.has(name));
}

/**
 * Deterministic multipart body for the upload workload: a fixed small binary
 * file plus a constant text field, built once per run so the measured request
 * is a single Buffer write. Both servers receive byte-identical payloads.
 */
function buildUploadPayload(cfg) {
  // The seed may come from --seed and is interpolated into multipart headers,
  // so keep only filename-safe characters (the JSON record payloads still use
  // the raw seed value).
  const token = String(cfg.seed).replace(/[^A-Za-z0-9_.-]/g, '_');
  const boundary = `----ferrobase-bench-${token}-${cfg.uploadBytes}`;
  const digest = crypto.createHash('sha256').update(`ferrobase-bench-${cfg.seed}`).digest();
  const file = Buffer.alloc(cfg.uploadBytes);
  for (let index = 0; index < cfg.uploadBytes; index += 1) {
    file[index] = digest[index % digest.length];
  }
  const filename = `bench-${token}.bin`;
  const head = Buffer.from(
    `--${boundary}\r\n` +
      `Content-Disposition: form-data; name="name"\r\n\r\n` +
      `upload-${token}\r\n` +
      `--${boundary}\r\n` +
      `Content-Disposition: form-data; name="${uploadFieldName()}"; filename="${filename}"\r\n` +
      'Content-Type: application/octet-stream\r\n\r\n'
  );
  const tail = Buffer.from(`\r\n--${boundary}--\r\n`);
  return {
    body: Buffer.concat([head, file, tail]),
    contentType: `multipart/form-data; boundary=${boundary}`,
    fileBytes: cfg.uploadBytes,
    filename,
    boundary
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

async function createCollections(server, cfg, collections) {
  const agent = makeAgent(server, 16);
  try {
    for (const name of collections) {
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
  } finally {
    agent.destroy();
  }
}

/**
 * Seeds the read collection in fixed-size batches with bounded memory: only
 * one batch's index array is alive at a time and record ids are not retained
 * (100k seeds must not need 100k JS objects). Progress is logged every 10%.
 */
async function seedReadRecords(server, cfg, agent) {
  const startedAt = performance.now();
  const totalBatches = Math.ceil(cfg.seedRecords / cfg.seedBatch);
  const progressStep = Math.max(cfg.seedBatch, Math.ceil(cfg.seedRecords / 10));
  let nextProgress = progressStep;
  for (let batch = 0; batch < totalBatches; batch += 1) {
    const base = batch * cfg.seedBatch;
    const count = Math.min(cfg.seedBatch, cfg.seedRecords - base);
    const indices = Array.from({ length: count }, (_, offset) => base + offset);
    await poolMap(indices, cfg.seedConcurrency, async (index) => {
      const response = await httpJson(server, 'POST', `/api/collections/${READ_COLLECTION}/records`, {
        token: server.token,
        agent,
        body: recordBody(`seed-${cfg.seed}-${index}`, index, cfg.seed)
      });
      if (!response.ok || !response.json || typeof response.json.id !== 'string') {
        fatal(
          `${server.label}: seeding record ${index} failed: ` +
            `${response.error ? response.error.message : `HTTP ${response.status}`} ` +
            `${(response.text || '').slice(0, 300)}`
        );
      }
    });
    const done = base + count;
    if (cfg.seedRecords >= 2000 && (done >= nextProgress || done === cfg.seedRecords)) {
      const elapsed = performance.now() - startedAt;
      log(
        `${server.label}: seeded ${done}/${cfg.seedRecords} read records ` +
          `(${(done / (elapsed / 1000)).toFixed(0)} records/s)`
      );
      while (nextProgress <= done) nextProgress += progressStep;
    }
  }
  const elapsedMs = performance.now() - startedAt;
  return {
    count: cfg.seedRecords,
    elapsedMs: roundTo(elapsedMs, 1),
    recordsPerSec: roundTo(cfg.seedRecords / (elapsedMs / 1000), 1),
    batchSize: cfg.seedBatch,
    concurrency: cfg.seedConcurrency
  };
}

async function seedPatchPool(server, cfg, agent) {
  const patchIds = new Array(cfg.patchPool);
  const indices = Array.from({ length: cfg.patchPool }, (_, index) => index);
  await poolMap(indices, Math.min(cfg.seedConcurrency, 16), async (index) => {
    const response = await httpJson(
      server,
      'POST',
      `/api/collections/${UPDATE_COLLECTION}/records`,
      {
        token: server.token,
        agent,
        body: recordBody(`patch-${cfg.seed}-${index}`, index, cfg.seed)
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
  return patchIds;
}

async function setupServer(server, cfg) {
  const agent = makeAgent(server, Math.max(16, cfg.seedConcurrency));
  try {
    const auth = await httpJson(
      server,
      'POST',
      '/api/collections/_superusers/auth-with-password',
      { body: { identity: SU_EMAIL, password: SU_PASSWORD }, agent }
    );
    if (!auth.ok || !auth.json || typeof auth.json.token !== 'string') {
      const hint = server.managed
        ? ''
        : ' (external server: it must already have a superuser matching BENCH_SU_EMAIL/BENCH_SU_PASSWORD)';
      fatal(
        `${server.label} superuser authentication failed${hint}: ` +
          `${auth.error ? auth.error.message : `HTTP ${auth.status}`} ` +
          `${(auth.text || '').slice(0, 300)}`
      );
    }
    server.token = auth.json.token;

    const collections = requiredCollections(cfg);
    await createCollections(server, cfg, collections);

    server.seededReadRecords = 0;
    server.seededUpdateRecords = 0;
    server.seedStats = { read: null, update: null };

    if (collections.includes(READ_COLLECTION)) {
      server.seedStats.read = await seedReadRecords(server, cfg, agent);
      server.seededReadRecords = cfg.seedRecords;
    }
    if (collections.includes(UPDATE_COLLECTION)) {
      server.patchIds = await seedPatchPool(server, cfg, agent);
      server.seededUpdateRecords = cfg.patchPool;
    }
  } finally {
    agent.destroy();
  }
}

// ---------------------------------------------------------------------------
// Workloads and load generation
// ---------------------------------------------------------------------------

function uploadWorkloadLabel(cfg) {
  return `POST /api/collections/${UPLOAD_COLLECTION}/records (multipart, ${cfg.uploadBytes} B file)`;
}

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
    id: 'upload',
    label: `POST /api/collections/${UPLOAD_COLLECTION}/records (multipart)`,
    method: 'POST',
    auth: true,
    path: `/api/collections/${UPLOAD_COLLECTION}/records`,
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
  ).map((workload) =>
    workload.id === 'upload'
      ? { ...workload, label: uploadWorkloadLabel(cfg), upload: cfg.upload }
      : workload
  );
}

function deletePoolKey(round, concurrency) {
  return `${round}:${concurrency}`;
}

async function createDeletePool(server, round, concurrency, count) {
  const agent = makeAgent(server, 16);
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

  if (workload.id === 'upload') {
    return httpCall(server, 'POST', `/api/collections/${UPLOAD_COLLECTION}/records`, {
      token: server.token,
      rawBody: workload.upload.body,
      contentType: workload.upload.contentType,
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

/**
 * Latency sample store. Short cells keep every sample (exact nearest-rank
 * percentiles, unchanged from the original harness). Long/soak cells switch to
 * fixed-size histogram buckets so a multi-hour run cannot grow the process
 * memory without bound. Histogram percentiles are reported as bucket upper
 * bounds and flagged with `percentilesApproximate`.
 */
class LatencyRecorder {
  constructor(bounded) {
    this.bounded = bounded;
    this.buckets = bounded ? new Array(LATENCY_BUCKETS_MS.length + 1).fill(0) : null;
    this.values = bounded ? null : [];
    this.count = 0;
    this.sum = 0;
    this.min = Infinity;
    this.max = 0;
  }

  add(ms) {
    this.count += 1;
    this.sum += ms;
    if (ms < this.min) this.min = ms;
    if (ms > this.max) this.max = ms;
    if (this.bounded) {
      let bucket = LATENCY_BUCKETS_MS.length;
      for (let index = 0; index < LATENCY_BUCKETS_MS.length; index += 1) {
        if (ms <= LATENCY_BUCKETS_MS[index]) {
          bucket = index;
          break;
        }
      }
      this.buckets[bucket] += 1;
    } else {
      this.values.push(ms);
    }
  }

  histogramPercentile(p) {
    if (this.count === 0) return null;
    const rank = Math.ceil((p / 100) * this.count);
    let seen = 0;
    for (let index = 0; index < this.buckets.length; index += 1) {
      seen += this.buckets[index];
      if (seen >= rank) {
        return index < LATENCY_BUCKETS_MS.length
          ? LATENCY_BUCKETS_MS[index]
          : Math.max(this.max, LATENCY_BUCKETS_MS[LATENCY_BUCKETS_MS.length - 1]);
      }
    }
    return this.max;
  }

  summary() {
    if (this.count === 0) {
      return {
        samples: 0,
        p50Ms: null,
        p95Ms: null,
        p99Ms: null,
        minMs: null,
        maxMs: null,
        meanMs: null,
        percentilesApproximate: this.bounded
      };
    }
    const percentileOf = this.bounded
      ? (p) => this.histogramPercentile(p)
      : (p) => percentile(this.values.slice().sort((a, b) => a - b), p);
    return {
      samples: this.count,
      p50Ms: roundTo(percentileOf(50), 4),
      p95Ms: roundTo(percentileOf(95), 4),
      p99Ms: roundTo(percentileOf(99), 4),
      minMs: roundTo(this.min, 4),
      maxMs: roundTo(this.max, 4),
      meanMs: roundTo(this.sum / this.count, 4),
      percentilesApproximate: this.bounded
    };
  }
}

function buildMetrics({ recorder, requests, httpErrors, networkErrors, elapsedMs }) {
  const errors = httpErrors + networkErrors;
  const attempts = requests + networkErrors;
  const latency = recorder.summary();
  return {
    requests,
    httpErrors,
    networkErrors,
    errors,
    errorRate: attempts > 0 ? roundTo(errors / attempts, 6) : 0,
    elapsedMs: roundTo(elapsedMs, 3),
    rps: elapsedMs > 0 ? roundTo(requests / (elapsedMs / 1000), 2) : 0,
    p50Ms: latency.p50Ms,
    p95Ms: latency.p95Ms,
    p99Ms: latency.p99Ms,
    minMs: latency.minMs,
    maxMs: latency.maxMs,
    meanMs: latency.meanMs,
    samples: latency.samples,
    percentilesApproximate: latency.percentilesApproximate
  };
}

async function loadTimed({ server, workload, concurrency, round, agent, durationMs, boundedLatency }) {
  const startedAt = performance.now();
  const deadline = startedAt + durationMs;
  const recorder = new LatencyRecorder(boundedLatency);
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
      recorder.add(result.latencyMs);
      if (result.error) networkErrors += 1;
      else {
        requests += 1;
        if (!result.ok) httpErrors += 1;
      }
    }
  };

  await Promise.all(Array.from({ length: concurrency }, worker));
  return buildMetrics({
    recorder,
    requests,
    httpErrors,
    networkErrors,
    elapsedMs: performance.now() - startedAt
  });
}

async function loadFixed({ server, workload, concurrency, round, agent, count, queue, boundedLatency }) {
  const startedAt = performance.now();
  const recorder = new LatencyRecorder(boundedLatency);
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
      recorder.add(result.latencyMs);
      if (result.error) networkErrors += 1;
      else {
        requests += 1;
        if (!result.ok) httpErrors += 1;
      }
    }
  };

  await Promise.all(Array.from({ length: concurrency }, worker));
  return buildMetrics({
    recorder,
    requests,
    httpErrors,
    networkErrors,
    elapsedMs: performance.now() - startedAt
  });
}

async function runCell({ server, workload, concurrency, round, cfg }) {
  const agent = makeAgent(server, concurrency);
  const boundedLatency = cfg.boundedLatency;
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
        durationMs: cfg.warmupMs,
        boundedLatency
      });
    } else {
      warmup = await loadFixed({
        server,
        workload,
        concurrency,
        round,
        agent,
        count: Math.min(cfg.deleteWarmup, queue.length),
        queue,
        boundedLatency
      });
    }

    const metrics = workload.timed
      ? await loadTimed({
          server,
          workload,
          concurrency,
          round,
          agent,
          durationMs: cfg.durationMs,
          boundedLatency
        })
      : await loadFixed({
          server,
          workload,
          concurrency,
          round,
          agent,
          count: Math.min(cfg.deleteCount, queue.length),
          queue,
          boundedLatency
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
// Resource sampling (peak RSS / WAL size; locally managed servers only)
// ---------------------------------------------------------------------------

/** Peak/current RSS in KiB via `ps` (works on macOS and Linux). */
function processRssKb(pid) {
  if (!pid) return null;
  const result = spawnSync('ps', ['-o', 'rss=', '-p', String(pid)], {
    encoding: 'utf8',
    timeout: 2000
  });
  if (result.status !== 0) return null;
  const text = String(result.stdout || '').trim();
  return /^\d+$/.test(text) ? Number(text) : null;
}

/** Sum of `*-wal` files in the data dir; 0 when checkpointed, null when unreadable. */
function walBytes(dataDir) {
  if (!dataDir) return null;
  let total = 0;
  let found = false;
  try {
    for (const entry of fs.readdirSync(dataDir, { withFileTypes: true })) {
      if (!entry.isFile() || !entry.name.endsWith('-wal')) continue;
      try {
        total += fs.statSync(path.join(dataDir, entry.name)).size;
        found = true;
      } catch {
        // rotated/removed while sampling
      }
    }
  } catch {
    return null;
  }
  return found ? total : 0;
}

/**
 * Samples a managed server process once per interval: RSS via `ps` and the
 * SQLite WAL file size via `fs.stat`. Both are cheap; samples are bounded in
 * number (a fixed set of start/after-setup/peak/end values is retained).
 * External servers have no local pid/data dir, so their resource fields are
 * null instead of guessed.
 */
class ResourceSampler {
  constructor(server, sampleMs) {
    this.server = server;
    this.sampleMs = sampleMs;
    this.timer = null;
    this.stats = {
      rssKbStart: null,
      rssKbAfterSetup: null,
      rssKbPeak: null,
      rssKbEnd: null,
      walBytesStart: null,
      walBytesAfterSetup: null,
      walBytesPeak: null,
      walBytesEnd: null,
      samples: 0,
      sampleMs
    };
  }

  snapshot() {
    return {
      rssKb: this.server.pid ? processRssKb(this.server.pid) : null,
      walBytes: this.server.dataDir ? walBytes(this.server.dataDir) : null
    };
  }

  record(phase) {
    if (!this.server.managed) return;
    const snap = this.snapshot();
    const stats = this.stats;
    stats.samples += 1;
    if (snap.rssKb !== null) {
      if (stats.rssKbStart === null) stats.rssKbStart = snap.rssKb;
      if (phase === 'afterSetup' && stats.rssKbAfterSetup === null) stats.rssKbAfterSetup = snap.rssKb;
      stats.rssKbPeak = stats.rssKbPeak === null ? snap.rssKb : Math.max(stats.rssKbPeak, snap.rssKb);
      stats.rssKbEnd = snap.rssKb;
    }
    if (snap.walBytes !== null) {
      if (stats.walBytesStart === null) stats.walBytesStart = snap.walBytes;
      if (phase === 'afterSetup' && stats.walBytesAfterSetup === null) {
        stats.walBytesAfterSetup = snap.walBytes;
      }
      stats.walBytesPeak =
        stats.walBytesPeak === null ? snap.walBytes : Math.max(stats.walBytesPeak, snap.walBytes);
      stats.walBytesEnd = snap.walBytes;
    }
  }

  start() {
    if (!this.server.managed) return;
    this.record('start');
    if (this.sampleMs > 0) {
      this.timer = setInterval(() => this.record('during'), this.sampleMs);
      if (typeof this.timer.unref === 'function') this.timer.unref();
    }
  }

  mark(phase) {
    this.record(phase);
  }

  stop() {
    if (this.stopped) return this.stats;
    this.stopped = true;
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    this.record('end');
    return this.stats;
  }
}

// ---------------------------------------------------------------------------
// Rounds
// ---------------------------------------------------------------------------

async function runRound(roundIndex, cfg, endpoints, versions) {
  const round = roundIndex + 1;
  const roundDir = path.join(tempRoot, `round-${round}`);
  const dirs = {};
  for (const id of ['go', 'rust']) {
    if (!endpoints[id].managed) continue;
    dirs[id] = {
      data: path.join(roundDir, id, 'data'),
      cwd: path.join(roundDir, id, 'cwd'),
      log: path.join(roundDir, id, 'server.log')
    };
    fs.mkdirSync(dirs[id].data, { recursive: true });
    fs.mkdirSync(dirs[id].cwd, { recursive: true });
  }

  const makeServer = (id, label) => {
    const endpoint = endpoints[id];
    return {
      id,
      label,
      managed: endpoint.managed,
      baseUrl: endpoint.baseUrl,
      hostname: endpoint.hostname,
      port: endpoint.port,
      tls: endpoint.tls,
      insecure: cfg.tlsInsecure,
      dataDir: endpoint.managed ? dirs[id].data : null,
      logFile: endpoint.managed ? dirs[id].log : null,
      child: null,
      pid: null,
      token: null,
      patchIds: [],
      deleteQueues: new Map(),
      seedStats: { read: null, update: null },
      seededReadRecords: 0,
      seededUpdateRecords: 0
    };
  };
  const goServer = makeServer('go', 'Go PocketBase');
  const rustServer = makeServer('rust', 'Ferrobase');
  const servers = { go: goServer, rust: rustServer };
  const samplers = { go: null, rust: null };

  const localDirs = Object.keys(dirs).map((id) => `${id}: ${dirs[id].data}`);
  log(
    `round ${round}/${cfg.rounds}: ` +
      (localDirs.length > 0 ? `fresh data dirs (${localDirs.join(', ')})` : 'external endpoints only')
  );
  for (const id of Object.keys(dirs)) {
    seedSuperuser(servers[id].label, id === 'go' ? GO_BIN : RUST_BIN, id === 'go', dirs[id].data);
  }

  const managedArgs = {
    go: () => ['serve', `--http=127.0.0.1:${goServer.port}`, `--dir=${dirs.go.data}`],
    rust: () => ['serve', '--http', `127.0.0.1:${rustServer.port}`, '--dir', dirs.rust.data]
  };
  for (const id of Object.keys(dirs)) {
    const server = servers[id];
    server.child = startServer(
      server.label,
      id === 'go' ? GO_BIN : RUST_BIN,
      managedArgs[id](),
      dirs[id].cwd,
      dirs[id].log
    );
    server.pid = server.child.pid;
  }

  const roundStartedAt = new Date().toISOString();
  try {
    await Promise.all([
      waitForHealth(goServer.label, goServer, goServer.child, cfg),
      waitForHealth(rustServer.label, rustServer, rustServer.child, cfg)
    ]);
    log(
      `round ${round}: both servers healthy (` +
        [goServer, rustServer].map((server) => `${server.label} @ ${server.baseUrl}`).join(', ') +
        ')'
    );

    for (const id of Object.keys(servers)) {
      const sampler = new ResourceSampler(servers[id], cfg.resourceSampling ? cfg.sampleMs : 0);
      sampler.start();
      samplers[id] = sampler;
    }

    await Promise.all([setupServer(goServer, cfg), setupServer(rustServer, cfg)]);
    for (const sampler of Object.values(samplers)) if (sampler) sampler.mark('afterSetup');
    const readSeed = [
      goServer.seedStats.read ? `${goServer.seedStats.read.recordsPerSec} rec/s (Go)` : 'skipped (Go)',
      rustServer.seedStats.read
        ? `${rustServer.seedStats.read.recordsPerSec} rec/s (Rust)`
        : 'skipped (Rust)'
    ];
    const seededCounts = [
      goServer.seededReadRecords > 0 ? `${goServer.seededReadRecords} read` : null,
      goServer.seededUpdateRecords > 0 ? `${goServer.seededUpdateRecords} update` : null
    ].filter(Boolean);
    log(
      `round ${round}: seeded ${seededCounts.join(' + ') || 'no records'} per server; ` +
        `collections: ${requiredCollections(cfg).join(', ') || 'none'}; ` +
        `read seed rate: ${readSeed.join(', ')}`
    );

    const sizesAfterSetup = {
      go: dirs.go ? dirSize(dirs.go.data) : null,
      rust: dirs.rust ? dirSize(dirs.rust.data) : null
    };

    const cells = [];
    let orderIndex = 0;
    for (const concurrency of cfg.concurrencies) {
      for (const workload of activeWorkloads(cfg)) {
        const order = (roundIndex + orderIndex) % 2 === 0 ? ['go', 'rust'] : ['rust', 'go'];
        orderIndex += 1;
        for (const serverId of order) {
          const server = servers[serverId];
          const cell = await runCell({ server, workload, concurrency, round, cfg });
          for (const candidate of [goServer, rustServer]) {
            if (candidate.child && candidate.child.exitCode !== null) {
              fatal(`${candidate.label} exited during benchmarking`);
            }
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
              `errors=${cell.metrics.errors}` +
              (cell.metrics.percentilesApproximate ? '  (histogram p95)' : '')
          );
        }
      }
    }

    const roundEndedAt = new Date().toISOString();
    const resources = {};
    for (const id of Object.keys(servers)) {
      resources[id] = samplers[id] ? samplers[id].stop() : null;
    }

    await Promise.all([stopServer(goServer.child), stopServer(rustServer.child)]);

    const sizesFinal = {
      go: dirs.go ? dirSize(dirs.go.data) : null,
      rust: dirs.rust ? dirSize(dirs.rust.data) : null
    };

    if (!cfg.keep && fs.existsSync(roundDir)) fs.rmSync(roundDir, { recursive: true, force: true });

    const hostInfo = (id) => {
      const server = servers[id];
      const version = id === 'go' ? versions.go.binaryVersion : versions.rust.binaryVersion;
      return {
        managed: server.managed,
        url: server.baseUrl,
        port: server.port,
        baseUrl: server.baseUrl,
        tls: server.tls,
        dataDir: server.dataDir,
        binaryVersion: version,
        dataDirBytesAfterSetup: sizesAfterSetup[id],
        dataDirBytesFinal: sizesFinal[id],
        seed: server.seedStats.read,
        resources: resources[id]
      };
    };

    return {
      round,
      startedAt: roundStartedAt,
      endedAt: roundEndedAt,
      hosts: { go: hostInfo('go'), rust: hostInfo('rust') },
      cells
    };
  } catch (error) {
    if (dirs.go) tailLog('Go PocketBase', dirs.go.log);
    if (dirs.rust) tailLog('Ferrobase', dirs.rust.log);
    throw error;
  } finally {
    for (const sampler of Object.values(samplers)) if (sampler) sampler.stop();
    await Promise.all([stopServer(goServer.child), stopServer(rustServer.child)]);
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
  const anyRemote = doc.rounds.some(
    (round) => !round.hosts.go.managed || !round.hosts.rust.managed
  );
  const hostsText = anyRemote
    ? 'Endpoints were supplied externally (`--go-url`/`--rust-url`); the harness seeded and ' +
      'measured them over the network without starting them.'
    : 'Both servers start on fresh temporary data dirs, loopback only.';
  lines.push(
    `Identical HTTP workloads, keep-alive. ${hostsText} ` +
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
  lines.push(`- Endpoints: Go \`${doc.endpoints.go}\`, Rust \`${doc.endpoints.rust}\``);
  lines.push(`- Data seed: \`${cfg.seed}\``);
  lines.push('');
  lines.push('## Servers');
  lines.push('');
  lines.push(
    markdownTable(
      ['Role', 'Endpoint', 'Managed by harness', 'Self-reported version', 'Source / SHA-256'],
      [
        [
          'Go PocketBase (oracle)',
          `\`${doc.endpoints.go}\``,
          doc.binaries.go.local ? 'yes (fresh data dir)' : 'no (external)',
          doc.binaries.go.binaryVersion ? `\`${doc.binaries.go.binaryVersion}\`` : 'n/a',
          doc.binaries.go.sha256
            ? doc.binaries.go.sourceDescribe
              ? `\`${doc.binaries.go.sourceDescribe}\` / \`${doc.binaries.go.sha256.slice(0, 16)}…\``
              : `\`${doc.binaries.go.sha256.slice(0, 16)}…\``
            : 'n/a (external)'
        ],
        [
          'Rust Ferrobase',
          `\`${doc.endpoints.rust}\``,
          doc.binaries.rust.local ? 'yes (fresh data dir)' : 'no (external)',
          doc.binaries.rust.binaryVersion ? `\`${doc.binaries.rust.binaryVersion}\`` : 'n/a',
          doc.binaries.rust.sha256
            ? doc.binaries.rust.sourceDescribe
              ? `\`${doc.binaries.rust.sourceDescribe}\` / \`${doc.binaries.rust.sha256.slice(0, 16)}…\``
              : `\`${doc.binaries.rust.sha256.slice(0, 16)}…\``
            : 'n/a (external)'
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
        ['Data seed (timestamp-based unless --seed)', `\`${cfg.seed}\``],
        ['Read collection records', cfg.workloads.includes('list') || cfg.workloads.includes('filter_sort')
          ? `${cfg.seedRecords} (batches of ${cfg.seedBatch}, ${cfg.seedConcurrency} concurrent)`
          : 'not selected (0 seeded)'],
        ['Update pool records', cfg.workloads.includes('update') ? String(cfg.patchPool) : 'not selected'],
        ['Upload workload', cfg.workloads.includes('upload') ? `multipart, ${cfg.uploadBytes} B file` : 'not selected'],
        ['Delete workload', cfg.deleteEnabled ? `${cfg.deleteCount} deletes (+${cfg.deleteWarmup} warmup)` : 'disabled'],
        ['Workloads', cfg.workloads.join(', ')],
        ['Latency percentiles', cfg.boundedLatency ? 'bounded histogram (approximate)' : 'exact nearest-rank'],
        ['Resource sampling', cfg.resourceSampling ? `every ${cfg.sampleMs} ms (RSS via ps, WAL via file size)` : 'start/after-seed/end snapshots only'],
        ['HTTP keep-alive', 'yes (node Agent, maxSockets = concurrency)'],
        ['Authentication', `superuser ${doc.binaries.superuserEmail} (Bearer token, same for both)`],
        ['Request timeout', `${cfg.requestTimeoutMs} ms`],
        ['Raw JSON', `\`${jsonRelativePath}\``]
      ]
    )
  );
  lines.push('');
  lines.push('## Method');
  lines.push('');
  const methodBullets = [
    '- Both servers start on brand-new temporary data dirs (one dir per server), bind to `127.0.0.1`, and are polled for `/api/health` before any workload runs.',
    `- Both servers get the same superuser, the same base collections and the same data seed (\`${cfg.seed}\`), all created over the public REST API.` +
      (cfg.workloads.includes('list') || cfg.workloads.includes('filter_sort')
        ? ` Each gets ${cfg.seedRecords} read records.`
        : '') +
      (cfg.workloads.includes('update') ? ` Each gets ${cfg.patchPool} update records.` : ''),
    '- Seeding is batched and memory-bounded: one batch of indices is alive at a time, ids are not retained for the read collection, and progress is logged every 10% so 10k/100k runs are observable.',
    '- The read collection is immutable during the run; create/update/delete use separate collections so read numbers are not polluted.',
    `- Workloads run: ${cfg.workloads.join(', ')}.` +
      (cfg.workloads.includes('upload')
        ? ` Upload is a single multipart \`POST\` with a ${cfg.uploadBytes}-byte binary file plus a text field, plus a separate upload collection.`
        : ''),
    '- Every timed cell runs a warmup and then a fixed-duration measurement. Delete is fixed-count, so its req/s is `deletes / elapsed`.',
    '- Server order alternates per cell (`(round + cellIndex) % 2`), so neither server always runs on the warmer machine/cache state.',
    '- Reported `req/s` counts completed HTTP responses; `errors` counts non-2xx responses plus network/timeout errors. Percentiles use completed HTTP responses.',
    cfg.boundedLatency
      ? `- Long-window runs keep latency in fixed histogram buckets (no unbounded sample array) and sample server RSS/WAL size every ${cfg.sampleMs} ms; histogram percentiles are bucket upper bounds, so they are coarse but memory-bounded.`
      : '- Latency samples are kept exactly (short measured windows), so percentiles are exact nearest-rank.',
    `- Headline values are medians across ${cfg.rounds} rounds; spread is max−min of the per-round values. A single run is not evidence of a winner.`
  ];
  lines.push(methodBullets.join('\n'));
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

  lines.push('## Data directories and resources');
  lines.push('');
  const dataRows = [];
  for (const round of doc.rounds) {
    dataRows.push([
      String(round.round),
      round.hosts.go.managed
        ? `${fmtBytes(round.hosts.go.dataDirBytesAfterSetup)} → ${fmtBytes(round.hosts.go.dataDirBytesFinal)}`
        : 'external',
      round.hosts.rust.managed
        ? `${fmtBytes(round.hosts.rust.dataDirBytesAfterSetup)} → ${fmtBytes(round.hosts.rust.dataDirBytesFinal)}`
        : 'external'
    ]);
  }
  lines.push(
    markdownTable(
      ['Round', 'Go data dir (after seed → final)', 'Rust data dir (after seed → final)'],
      dataRows
    )
  );
  lines.push('');
  const resourceRows = [];
  for (const round of doc.rounds) {
    for (const id of ['go', 'rust']) {
      const host = round.hosts[id];
      const res = host.resources;
      if (!host.managed || !res) {
        resourceRows.push([String(round.round), id === 'go' ? 'Go' : 'Rust', 'external', 'n/a', 'n/a', 'n/a', 'n/a']);
        continue;
      }
      resourceRows.push([
        String(round.round),
        id === 'go' ? 'Go' : 'Rust',
        res.samples,
        res.rssKbAfterSetup === null ? 'n/a' : fmtBytes(res.rssKbAfterSetup * 1024),
        res.rssKbPeak === null ? 'n/a' : fmtBytes(res.rssKbPeak * 1024),
        res.walBytesAfterSetup === null ? 'n/a' : fmtBytes(res.walBytesAfterSetup),
        res.walBytesPeak === null ? 'n/a' : fmtBytes(res.walBytesPeak)
      ]);
    }
  }
  lines.push(
    markdownTable(
      [
        'Round',
        'Server',
        'Samples',
        'RSS after seed',
        'Peak RSS',
        'WAL after seed',
        'Peak WAL'
      ],
      resourceRows
    )
  );
  lines.push('');
  lines.push(
    'RSS is sampled from `ps -o rss=` for the server process; WAL is the size of `*-wal` files in its data dir. ' +
      'Values are null for external endpoints because the harness cannot inspect another host. ' +
      'For very short runs the sampler has too few samples to catch a transient peak, so treat these as lower bounds.'
  );
  lines.push('');

  lines.push('## Caveats');
  lines.push('');
  const caveatBullets = [
    anyRemote
      ? '- Endpoints were external: TLS/remote latency, the proxy chain and the other host\'s load are part of the measurement, and the harness cannot report their RSS/WAL. Both endpoints must already have a matching superuser.'
      : '- Loopback HTTP only: no TLS, no reverse proxy, no network latency. Results measure server + local SQLite work, plus the Node.js client. Use `--go-url`/`--rust-url` for a TLS/remote hop.',
    '- Both servers run with their default request logging/settings. The harness does not tune either one.',
    '- The Node.js client is a single process; at high concurrency it can become the bottleneck and compress differences.',
    '- Rounds run sequentially on one machine, so thermal/frequency drift and background load remain possible. Alternating order and reporting spread mitigate, but do not eliminate, that bias.',
    cfg.boundedLatency
      ? '- This run used bounded latency histograms: percentiles are bucket upper bounds (coarse), not exact samples, because a long run cannot retain every latency.'
      : '- Percentiles are nearest-rank over the requests completed in the measured window; delete cells are fixed-count and therefore shorter at low latency.',
    '- The collections intentionally omit `created`/`updated` autodate fields (PocketBase rejects `sort=-created` without them); sorting uses the numeric `score` field.',
    '- Large seeding is part of the wall-clock runtime, not of any measured cell: 10k records take minutes to seed over the public REST API, 100k proportionally longer. Warm-up is intentionally short so it does not hide cold-start behaviour.',
    '- The upload workload creates one immutable record plus a small file per request, so the data dir and WAL grow during upload cells; that growth is included in the data-dir/resource columns.',
    '- `--only` still authenticates and seeds the collections its workloads need, so `--only upload` skips the 10k read seed on purpose.',
    '- Use at least three rounds before drawing conclusions. This file reports medians and spread rather than a single-run winner.'
  ];
  lines.push(caveatBullets.join('\n'));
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

  // A timestamp-based data seed keeps separate runs distinguishable in the
  // record names/notes while remaining identical on both servers within a run.
  if (cfg.seed === null) cfg.seed = String(Math.floor(Date.now() / 1000));
  cfg.workloads = activeWorkloads(cfg).map((workload) => workload.id);
  cfg.upload = cfg.workloads.includes('upload') ? buildUploadPayload(cfg) : null;

  log(
    `config: rounds=${cfg.rounds} concurrency=${cfg.concurrencies.join(',')} ` +
      `duration=${cfg.durationMs}ms warmup=${cfg.warmupMs}ms ` +
      `records=${cfg.seedRecords} patchPool=${cfg.patchPool} seed=${cfg.seed} ` +
      `workloads=${cfg.workloads.join(',')} ` +
      `delete=${cfg.deleteEnabled ? cfg.deleteCount : 'off'}` +
      (cfg.soakSeconds !== null ? ` soak=${cfg.soakSeconds}s` : '')
  );

  ensureBinaries(cfg);
  const versions = probeServerVersions(cfg);

  for (const id of ['go', 'rust']) {
    if (id === 'go' ? cfg.goUrl : cfg.rustUrl) {
      warn(
        `using an external ${id === 'go' ? 'Go PocketBase' : 'Ferrobase'} endpoint ` +
          `(${id === 'go' ? cfg.goUrl.baseUrl : cfg.rustUrl.baseUrl}): the harness will DELETE and ` +
          `recreate the bench collections and seed records there — use a disposable server only`
      );
    }
  }
  if (cfg.seedRecords >= 5000) {
    warn(
      `large seed: ${cfg.seedRecords} records per server over the public REST API. ` +
        'Seeding time dominates wall clock (roughly 300-1500 records/s per server on a laptop); ' +
        'see docs/bench/README.md for the expected-runtime table.'
    );
  }
  if (cfg.workloads.includes('upload')) {
    log(`upload workload: ${cfg.uploadBytes} B multipart file per create request`);
  }

  const localPorts = {};
  for (const id of ['go', 'rust']) {
    const external = id === 'go' ? cfg.goUrl : cfg.rustUrl;
    if (external) continue;
    localPorts[id] = await resolveFreePort(
      id === 'go' ? cfg.goPort : cfg.rustPort,
      id === 'go' ? 'Go' : 'Rust',
      null
    );
  }

  const endpoints = {};
  for (const id of ['go', 'rust']) {
    const external = id === 'go' ? cfg.goUrl : cfg.rustUrl;
    if (external) {
      endpoints[id] = { managed: false, ...external };
    } else {
      endpoints[id] = {
        managed: true,
        hostname: '127.0.0.1',
        port: localPorts[id],
        tls: false,
        baseUrl: `http://127.0.0.1:${localPorts[id]}`
      };
    }
  }
  cfg.endpoints = endpoints;
  log(
    `endpoints: Go ${endpoints.go.baseUrl} (${endpoints.go.managed ? 'managed' : 'external'}), ` +
      `Rust ${endpoints.rust.baseUrl} (${endpoints.rust.managed ? 'managed' : 'external'})`
  );

  const [goBinHash, rustBinHash] = await Promise.all([
    endpoints.go.managed ? sha256File(GO_BIN) : Promise.resolve(null),
    endpoints.rust.managed ? sha256File(RUST_BIN) : Promise.resolve(null)
  ]);

  tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-bench.'));
  log(`temporary data root: ${tempRoot}`);

  const startedAt = new Date();
  const environment = environmentInfo();
  environment.loadavgStart = os.loadavg();
  const rounds = [];
  for (let index = 0; index < cfg.rounds; index += 1) {
    rounds.push(await runRound(index, cfg, endpoints, versions));
  }
  const endedAt = new Date();
  environment.loadavgEnd = os.loadavg();

  const summary = buildSummary(rounds, cfg);
  const repo = gitInfo();
  const doc = {
    schema: 2,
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
    endpoints: { go: endpoints.go.baseUrl, rust: endpoints.rust.baseUrl },
    ports: {
      go: endpoints.go.managed ? endpoints.go.port : null,
      rust: endpoints.rust.managed ? endpoints.rust.port : null
    },
    config: {
      rounds: cfg.rounds,
      concurrencies: cfg.concurrencies,
      durationMs: cfg.durationMs,
      warmupMs: cfg.warmupMs,
      seed: cfg.seed,
      seedRecords: cfg.seedRecords,
      seedBatch: cfg.seedBatch,
      seedConcurrency: cfg.seedConcurrency,
      patchPool: cfg.patchPool,
      workloads: cfg.workloads,
      uploadBytes: cfg.workloads.includes('upload') ? cfg.uploadBytes : null,
      soakSeconds: cfg.soakSeconds,
      boundedLatency: cfg.boundedLatency,
      resourceSampling: cfg.resourceSampling,
      sampleMs: cfg.resourceSampling ? cfg.sampleMs : 0,
      deleteEnabled: cfg.deleteEnabled,
      deleteCount: cfg.deleteEnabled ? cfg.deleteCount : 0,
      deleteWarmup: cfg.deleteWarmup,
      requestTimeoutMs: cfg.requestTimeoutMs,
      healthTimeoutSec: cfg.healthTimeoutSec,
      collections: {},
      collectionSchema: collectionDefinition(READ_COLLECTION)
    },
    binaries: {
      go: {
        local: endpoints.go.managed,
        path: endpoints.go.managed ? fs.realpathSync(GO_BIN) : null,
        pathAsInvoked: endpoints.go.managed ? GO_BIN : null,
        binaryVersion: versions.go.binaryVersion,
        sourceDescribe: versions.go.source ? versions.go.source.describe : null,
        sourceCommit: versions.go.source ? versions.go.source.commit : null,
        sourceRoot: versions.go.source ? versions.go.source.root : null,
        sizeBytes: endpoints.go.managed ? fs.statSync(GO_BIN).size : null,
        sha256: goBinHash
      },
      rust: {
        local: endpoints.rust.managed,
        path: endpoints.rust.managed ? fs.realpathSync(RUST_BIN) : null,
        pathAsInvoked: endpoints.rust.managed ? RUST_BIN : null,
        binaryVersion: versions.rust.binaryVersion,
        sourceDescribe: repo ? repo.describe : null,
        sourceCommit: repo ? repo.head : null,
        sizeBytes: endpoints.rust.managed ? fs.statSync(RUST_BIN).size : null,
        sha256: rustBinHash
      },
      superuserEmail: SU_EMAIL
    },
    rounds,
    summary
  };
  for (const name of requiredCollections(cfg)) {
    doc.config.collections[name] = collectionDefinition(name);
  }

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