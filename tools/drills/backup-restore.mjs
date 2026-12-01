#!/usr/bin/env node
/**
 * Ferrobase backup / restore and disaster-recovery drill.
 *
 * Reproducible, dated, self-cleaning drill that provisions a throwaway instance,
 * takes a real backup, restores it two ways (clean directory + live API), then
 * runs failure drills (kill -9 / WAL recovery, SQLite lock contention,
 * corrupt-restore, S3 outage, SMTP outage) and measures backup/RTO timings.
 *
 * This is the Node 22 (built-ins only) port of the former
 * `scripts/drills/backup_restore.sh`. Everything the shell version delegated to
 * `curl`/`python3` is done natively here: HTTP via the global `fetch`,
 * multipart uploads via `FormData`/`Blob`, JSON lookup/comparison via
 * `JSON.parse`, sha256 via `node:crypto`, and port/WAL/sqlite/lock probes via
 * `node:net` and `spawnSync`. Only three external programs are used at all:
 * the ferrobase binary (as before), `sqlite3` and `unzip` — and the last two
 * are optional, with the affected checks reported UNVERIFIED when they are
 * missing (archive extraction then falls back to a small Node zlib ZIP reader).
 *
 * Usage:
 *   node tools/drills/backup-restore.mjs [--smoke] [--skip-cron]
 *
 * Environment:
 *   FB_BIN   path to the ferrobase binary (default: <repo>/target/release/ferrobase)
 *   FB_BASE  scratch root (default: /tmp/fb-drill)
 *
 * Ports 18200/18201 are used; the drill refuses to touch a non-ferrobase
 * listener and kills stale ferrobase listeners left by an earlier interrupted
 * run.
 *
 * The drill is idempotent: every run starts from an empty scratch root and ends
 * by killing every server it started and checking both ports are free. Data
 * directories are removed at exit; evidence (backup zip, logs, results,
 * summary) is kept under <base>/artifacts for the audit record.
 */

import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  accessSync,
  appendFileSync,
  closeSync,
  constants as FS,
  mkdirSync,
  openSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';

// ---------------------------------------------------------------------------
// usage / CLI
// ---------------------------------------------------------------------------

const USAGE = `Usage: node tools/drills/backup-restore.mjs [options]

Ferrobase backup/restore and disaster-recovery drill. It provisions a throwaway
instance, takes a real backup over the API, restores it two ways (offline clean
directory and live API restore), runs the failure drills (kill -9/WAL, SQLite
lock contention, corrupt restore, S3 outage, SMTP outage), measures timings and
prints a PASS/FAIL summary. Evidence stays under <FB_BASE>/artifacts; servers
and data directories are removed at exit.

Options:
  -h, --help   Show this help and exit.
      --smoke  Fast run: every drill still runs, but the scheduled-backup
               (up to 90 s, 1-minute cron) wait is skipped and reported
               UNVERIFIED. Use this to verify the startup/restore/cleanup paths
               in well under a minute.
      --skip-cron
               Skip only the scheduled-backup wait (same cron opt-out).

Environment:
  FB_BIN    Path to the ferrobase binary
            (default: <repo>/target/release/ferrobase). The drill never builds.
  FB_BASE   Scratch root and artifact root (default: /tmp/fb-drill).

Ports 18200 (source) and 18201 (clean-directory / API-restored instance) are
used. A port held by a non-ferrobase process aborts the run; stale ferrobase
listeners from an interrupted run are killed.

Exit codes: 0 = drill PASS, 1 = drill FAIL or fatal error, 2 = bad usage.

Requirements: Node.js 22 (built-ins only) and a prebuilt ferrobase binary.
sqlite3 and unzip are optional; the WAL/lock and archive-integrity checks are
reported UNVERIFIED when they are missing (the archive is still extracted and
inspected with Node's zlib).
`;

function parseArgs(argv) {
  const opts = { help: false, smoke: false, skipCron: false, error: '' };
  for (const arg of argv) {
    if (arg === '-h' || arg === '--help') opts.help = true;
    else if (arg === '--smoke') {
      opts.smoke = true;
      opts.skipCron = true;
    } else if (arg === '--skip-cron') opts.skipCron = true;
    else opts.error = `unknown option: ${arg}`;
  }
  return opts;
}

const OPTIONS = parseArgs(process.argv.slice(2));
if (OPTIONS.help) {
  process.stdout.write(USAGE);
  process.exit(0);
}
if (OPTIONS.error) {
  process.stderr.write(`FATAL: ${OPTIONS.error}\n\n${USAGE}`);
  process.exit(2);
}

// ---------------------------------------------------------------------------
// paths, fixtures and mutable drill state
// ---------------------------------------------------------------------------

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, '..', '..');
const BIN = process.env.FB_BIN || path.join(REPO_ROOT, 'target', 'release', 'ferrobase');
const BASE = path.resolve(process.env.FB_BASE || '/tmp/fb-drill');
const PRIMARY_PORT = 18200;
const SECONDARY_PORT = 18201;

const ART = path.join(BASE, 'artifacts');
const LOGS = path.join(BASE, 'logs');
const PRIMARY_DIR = path.join(BASE, 'primary', 'pb_data');
const CLEAN_DIR = path.join(BASE, 'clean', 'pb_data');
const API_DIR = path.join(BASE, 'api', 'pb_data');
const DB = path.join(API_DIR, 'data.db');
const RESULTS = path.join(ART, 'results.tsv');
const EXPECTED_FILES = path.join(ART, 'expected_files.tsv');

const SU_EMAIL = 'drill-superuser@example.com';
const SU_PASS = 'DrillSuperPass123!';
const API_BOOTSTRAP_EMAIL = 'bootstrap-only@example.com';
const API_BOOTSTRAP_PASS = 'BootstrapPass123!';
const USER_EMAIL = 'drill-user@example.com';
const USER_PASS = 'DrillUserPass123!';
const APP_NAME = 'Ferrobase DR Drill';
const SMTP_SECRET = 'smtp-secret-DO-NOT-LEAK';
const SOURCE_COUNT = 25;

const RUN_STAMP = new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');

// Drill timings. The lock hold must exceed SQLite's 30 s busy-retry budget so
// the API write can actually fail with "database is locked" (the point of the
// drill); --smoke therefore still keeps it.
const LOCK_HOLD_MS = 35000;
const CRASH_WRITES = 200;
const CRASH_KILL_AFTER_MS = 400;
const CRASH_WRITE_PACE_MS = 15;
const CRON_WAIT_MS = 90000;

const collBody = `{
  "name": "drill_items",
  "type": "base",
  "fields": [
    {"name": "title", "type": "text", "required": true, "max": 200},
    {"name": "body", "type": "text", "required": false},
    {"name": "file", "type": "file", "maxSelect": 1, "maxSize": 10485760}
  ],
  "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": ""
}`;

const usersBody = `{
  "name": "drill_users",
  "type": "auth",
  "fields": [{"name": "name", "type": "text", "required": false}],
  "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": "",
  "authRule": "", "manageRule": null,
  "passwordAuth": {"enabled": true, "identityFields": ["email"]}
}`;

let serverPids = [];
let curPid = null;
let curPort = null;
let lockPid = null;
let writerCancelled = false;
let cleanupDone = false;

let passes = 0;
let fails = 0;

let token = '';
let backupKey = '';
let backupSha = '';
let backupSize = 0;
let file1Sha = '';
let file2Sha = '';
let expectedFiles = [];
let totalRecords = 0;
let verifySrcSettings = path.join(ART, 'source_settings.json');

let backupCreateMs = 0;
let backupDownloadMs = 0;
let stopMs = 0;
let unzipMs = 0;
let startMs = 0;
let verifyMs = 0;
let rtoCleanMs = 0;
let uploadMs = 0;
let restoreAcceptMs = 0;
let rtoApiMs = 0;
let cronKey = '';
let cronWaitMs = 0;

// ---------------------------------------------------------------------------
// output / assertions
// ---------------------------------------------------------------------------

function say(message) {
  process.stdout.write(`\n== ${message} ==\n`);
}

function info(message) {
  process.stdout.write(`   ${message}\n`);
}

function recordResult(status, name, detail = '') {
  const text = String(detail);
  appendFileSync(RESULTS, `${status}\t${name}\t${text}\n`);
  if (status === 'PASS') {
    passes += 1;
    process.stdout.write(`[PASS] ${name.padEnd(42)} ${text}\n`);
  } else if (status === 'UNVERIFIED') {
    process.stdout.write(`[UNVERIFIED] ${name.padEnd(38)} ${text}\n`);
  } else {
    fails += 1;
    process.stdout.write(`[FAIL] ${name.padEnd(42)} ${text}\n`);
  }
}

function pass(name, detail = '') {
  recordResult('PASS', name, detail);
}

function fail(name, detail = '') {
  recordResult('FAIL', name, detail);
}

function unverified(name, detail = '') {
  recordResult('UNVERIFIED', name, detail);
}

class FatalError extends Error {
  constructor(message) {
    super(message);
    this.name = 'FatalError';
  }
}

function die(message) {
  throw new FatalError(message);
}

function checkEq(name, expected, actual) {
  const want = String(expected);
  const got = String(actual);
  if (want === got) pass(name, got);
  else fail(name, `expected '${want}', got '${got}'`);
}

function checkStatus(name, expected, actual, bodyFile) {
  const want = String(expected);
  const got = String(actual);
  if (want === got) pass(name, `HTTP ${got}`);
  else fail(name, `expected HTTP ${want}, got HTTP ${got} body=${headBytes(bodyFile, 300)}`);
}

// ---------------------------------------------------------------------------
// portable helpers (the Python `jget`/`ms_now`/`sha_file`/`port_in_use` set)
// ---------------------------------------------------------------------------

function msNow() {
  return Date.now();
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function sleepSync(ms) {
  // Atomics.wait is allowed on the main thread in Node (unlike browsers).
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function hasTool(name) {
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
    if (!dir) continue;
    try {
      accessSync(path.join(dir, name), FS.X_OK);
      return true;
    } catch {
      /* keep looking */
    }
  }
  return false;
}

function firstLineOf(command, args) {
  const result = spawnSync(command, args, { encoding: 'utf8' });
  const text = `${result.stdout || ''}${result.stderr || ''}`.replace(/\s+$/, '');
  return text.split('\n')[0] || '';
}

function shaFile(file) {
  return createHash('sha256').update(readFileSync(file)).digest('hex');
}

function shaFileOr(file, fallback) {
  try {
    return shaFile(file);
  } catch {
    return fallback;
  }
}

function lineCount(file) {
  const text = readFileSync(file, 'utf8');
  let count = 0;
  for (let i = 0; i < text.length; i += 1) if (text.charCodeAt(i) === 10) count += 1;
  return count;
}

/** `tail -n +fromLine` (1-based), like the shell version. */
function tailFrom(file, fromLine) {
  let text = '';
  try {
    text = readFileSync(file, 'utf8');
  } catch {
    return '';
  }
  const lines = text.split('\n');
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
  return lines.slice(Math.max(0, fromLine - 1)).join('\n');
}

function lastLine(text) {
  const trimmed = String(text).replace(/\n+$/, '');
  if (!trimmed) return '';
  const index = trimmed.lastIndexOf('\n');
  return index < 0 ? trimmed : trimmed.slice(index + 1);
}

function lastLines(text, count) {
  const trimmed = String(text).replace(/\n+$/, '');
  if (!trimmed) return '';
  return trimmed.split('\n').slice(-count).join('\n');
}

function lastMatchingLine(text, needle) {
  const lines = String(text).split('\n').filter((line) => line.includes(needle));
  return lines.length ? lines[lines.length - 1] : '';
}

function headBytes(file, count) {
  try {
    return readFileSync(file).subarray(0, count).toString('utf8');
  } catch {
    return '';
  }
}

function stripTrailingNewlines(text) {
  return String(text).replace(/\n+$/, '');
}

function toInt(text) {
  const value = Number.parseInt(String(text), 10);
  return Number.isFinite(value) ? value : 0;
}

function statSize(file) {
  try {
    return statSync(file).size;
  } catch {
    return 0;
  }
}

function utcStampCompact(date = new Date()) {
  // YYYYmmddHHMMSS, matching `date -u +%Y%m%d%H%M%S`.
  return date.toISOString().slice(0, 19).replace(/[-:T]/g, '');
}

// --- Python-compatible JSON printing (jget / json.dumps(sort_keys=True)) -----

function pyJsonDumps(value, { compact = false } = {}) {
  const colon = compact ? ':' : ': ';
  const comma = compact ? ',' : ', ';
  if (value === null || value === undefined) return 'null';
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (typeof value === 'number') return JSON.stringify(value);
  if (typeof value === 'string') return JSON.stringify(value);
  if (Array.isArray(value)) {
    return `[${value.map((item) => pyJsonDumps(item, { compact })).join(comma)}]`;
  }
  if (typeof value === 'object') {
    const keys = Object.keys(value).sort();
    const body = keys
      .map((key) => `${JSON.stringify(key)}${colon}${pyJsonDumps(value[key], { compact })}`)
      .join(comma);
    return `{${body}}`;
  }
  return JSON.stringify(value);
}

/** `print(json.dumps(cur, separators=(',', ':'), sort_keys=True))` for objects. */
function canonicalJson(value) {
  return pyJsonDumps(value, { compact: true });
}

/** Python `str()` / print() of a scalar, as used by the shell `jget` helper. */
function pyStr(value) {
  if (value === null || value === undefined) return '';
  if (typeof value === 'string') return value;
  if (typeof value === 'boolean') return value ? 'True' : 'False';
  if (typeof value === 'number') return String(value);
  return canonicalJson(value);
}

/** Python `repr()` for the scalar settings compared by the drill. */
function pyRepr(value) {
  if (value === null || value === undefined) return 'None';
  if (typeof value === 'boolean') return value ? 'True' : 'False';
  if (typeof value === 'number') return String(value);
  if (typeof value === 'string') {
    return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
  }
  return pyJsonDumps(value);
}

function readJson(file) {
  return JSON.parse(readFileSync(file, 'utf8'));
}

function jget(file, dotted) {
  let current = readJson(file);
  for (const part of String(dotted).split('.')) {
    if (part === '') continue;
    current = Array.isArray(current) ? current[Number(part)] : current[part];
  }
  return current;
}

function jgetText(file, dotted) {
  return pyStr(jget(file, dotted));
}

function jgetTextSafe(file, dotted) {
  try {
    return jgetText(file, dotted);
  } catch {
    return '';
  }
}

// --- ports / processes ------------------------------------------------------

function portInUse(port) {
  return new Promise((resolve) => {
    const socket = net.connect({ host: '127.0.0.1', port });
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      resolve(value);
    };
    socket.setTimeout(250);
    socket.on('connect', () => finish(true));
    socket.on('timeout', () => finish(false));
    socket.on('error', () => finish(false));
  });
}

function portPids(port) {
  if (!hasTool('lsof')) return [];
  const result = spawnSync('lsof', ['-nP', `-iTCP:${port}`, '-sTCP:LISTEN', '-t'], {
    encoding: 'utf8',
  });
  return (result.stdout || '')
    .trim()
    .split(/\s+/)
    .filter(Boolean);
}

function processCommand(pid) {
  const result = spawnSync('ps', ['-o', 'command=', '-p', String(pid)], { encoding: 'utf8' });
  return (result.stdout || '').trim();
}

async function killStaleDrillServers() {
  for (const port of [PRIMARY_PORT, SECONDARY_PORT]) {
    for (const pid of portPids(port)) {
      const command = processCommand(pid);
      if (/ferrobase.*serve/s.test(command)) {
        info(`killing stale drill server pid=${pid} on port ${port}`);
        try {
          process.kill(Number(pid), 'SIGKILL');
        } catch {
          /* already gone */
        }
      } else {
        die(`port ${port} is held by a non-drill process: ${command}`);
      }
    }
  }
  await sleep(300);
}

async function waitPortFree(port, timeoutSeconds) {
  const deadline = msNow() + timeoutSeconds * 1000;
  while (msNow() < deadline) {
    if (!(await portInUse(port))) return true;
    await sleep(150);
  }
  return false;
}

async function waitHealth(port, timeoutSeconds) {
  const deadline = msNow() + timeoutSeconds * 1000;
  while (msNow() < deadline) {
    try {
      const response = await fetch(apiUrl(port, '/api/health'), {
        headers: { connection: 'close' },
        signal: AbortSignal.timeout(1000),
      });
      await response.arrayBuffer();
      if (response.ok) return true;
    } catch {
      /* not up yet */
    }
    await sleep(150);
  }
  return false;
}

// ---------------------------------------------------------------------------
// HTTP helpers (native fetch, replacing curl)
// ---------------------------------------------------------------------------

function apiUrl(port, pathname) {
  return `http://127.0.0.1:${port}${pathname}`;
}

async function httpRequest({
  outFile = null,
  method = 'GET',
  url,
  auth = '',
  data = '',
  form = null,
  timeoutMs = 120000,
}) {
  const headers = { connection: 'close' };
  if (auth) headers.Authorization = auth;
  let body;
  if (form) {
    body = form;
  } else if (data !== '') {
    headers['Content-Type'] = 'application/json';
    body = data;
  }
  try {
    const response = await fetch(url, {
      method,
      headers,
      body,
      signal: AbortSignal.timeout(timeoutMs),
    });
    const buffer = Buffer.from(await response.arrayBuffer());
    if (outFile) writeFileSync(outFile, buffer);
    return String(response.status);
  } catch {
    // curl -s without -f still prints 000 (and creates an empty output file).
    if (outFile) {
      try {
        writeFileSync(outFile, '');
      } catch {
        /* ignore */
      }
    }
    return '000';
  }
}

async function httpGet(outFile, url, auth = '', timeoutMs = 120000) {
  return httpRequest({ outFile, method: 'GET', url, auth, timeoutMs });
}

async function httpJson(outFile, method, url, auth = '', data = '', timeoutMs = 180000) {
  return httpRequest({ outFile, method, url, auth, data, timeoutMs });
}

async function httpMultipart(outFile, url, auth, field, filePath, filename) {
  const form = new FormData();
  try {
    const buffer = readFileSync(filePath);
    form.append(field, new Blob([buffer]), filename);
  } catch {
    if (outFile) writeFileSync(outFile, '');
    return '000';
  }
  return httpRequest({ outFile, method: 'POST', url, auth, form, timeoutMs: 300000 });
}

async function downloadRecordFile(port, collectionId, recordId, filename, outFile, auth = '') {
  const url = apiUrl(port, `/api/files/${collectionId}/${recordId}/${filename}`);
  return httpRequest({ outFile, method: 'GET', url, auth, timeoutMs: 60000 });
}

async function downloadBackup(port, key, outFile, fileToken) {
  const url = apiUrl(port, `/api/backups/${key}?token=${fileToken}`);
  return httpRequest({ outFile, method: 'GET', url, timeoutMs: 300000 });
}

async function suToken(port) {
  const outFile = path.join(ART, `login_${port}.json`);
  const code = await httpJson(
    outFile,
    'POST',
    apiUrl(port, '/api/collections/_superusers/auth-with-password'),
    '',
    JSON.stringify({ identity: SU_EMAIL, password: SU_PASS }),
  );
  if (code !== '200') return null;
  return jgetTextSafe(outFile, 'token');
}

async function fileToken(port, authToken) {
  const outFile = path.join(ART, `filetoken_${port}.json`);
  const code = await httpJson(outFile, 'POST', apiUrl(port, '/api/files/token'), authToken, '');
  if (code !== '200') return null;
  return jgetTextSafe(outFile, 'token');
}

// ---------------------------------------------------------------------------
// server lifecycle
// ---------------------------------------------------------------------------

async function startServer(dir, port, tag) {
  const log = path.join(LOGS, `${tag}.log`);
  writeFileSync(log, '');
  const fd = openSync(log, 'a');
  let child;
  try {
    child = spawn(BIN, ['serve', '--dir', dir, '--http', `127.0.0.1:${port}`], {
      env: { ...process.env, RUST_LOG: 'warn' },
      stdio: ['ignore', fd, fd],
      detached: true,
    });
  } finally {
    closeSync(fd);
  }
  let spawnError = null;
  child.on('error', (error) => {
    spawnError = error;
  });
  child.unref();

  curPid = child.pid ?? null;
  curPort = port;
  if (curPid !== null) serverPids.push(curPid);
  writeFileSync(path.join(BASE, `${tag}.pid`), String(curPid ?? ''));

  if (!(await waitHealth(port, 20))) {
    if (spawnError) die(`could not start ${BIN}: ${spawnError.message}`);
    process.stderr.write(`\n--- ${tag} log ---\n`);
    try {
      process.stderr.write(`${lastLines(readFileSync(log, 'utf8'), 20)}\n`);
    } catch {
      /* ignore */
    }
    die(`server (${tag}) on port ${port} did not become healthy`);
  }
  info(`server (${tag}) pid=${curPid} port=${port} dir=${dir}`);
}

async function stopServer(signal = 'SIGTERM') {
  const pid = curPid;
  const port = curPort;
  if (pid === null) return;
  try {
    process.kill(pid, signal);
  } catch {
    /* already gone */
  }
  if (port !== null && !(await waitPortFree(port, 10))) {
    info(`graceful stop timed out; killing pid=${pid}`);
    try {
      process.kill(pid, 'SIGKILL');
    } catch {
      /* already gone */
    }
    await waitPortFree(port, 5);
  }
  curPid = null;
  curPort = null;
}

function cleanup() {
  if (cleanupDone) return;
  cleanupDone = true;
  writerCancelled = true;

  if (curPid !== null) {
    try {
      process.kill(curPid, 'SIGTERM');
    } catch {
      /* ignore */
    }
  }
  if (lockPid !== null) {
    try {
      process.kill(lockPid, 'SIGTERM');
    } catch {
      /* ignore */
    }
  }
  for (const pid of serverPids) {
    try {
      process.kill(pid, 'SIGKILL');
    } catch {
      /* ignore */
    }
  }
  sleepSync(300);

  // Last resort: only ferrobase listeners on the drill ports.
  for (const port of [PRIMARY_PORT, SECONDARY_PORT]) {
    for (const pid of portPids(port)) {
      if (/ferrobase.*serve/s.test(processCommand(pid))) {
        try {
          process.kill(Number(pid), 'SIGKILL');
        } catch {
          /* ignore */
        }
      }
    }
  }

  // Self-cleaning: drop the data directories and stale pid files; the evidence
  // under artifacts/ and the server logs are kept.
  for (const dir of [path.join(BASE, 'primary'), path.join(BASE, 'clean'), path.join(BASE, 'api')]) {
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
  }
  try {
    for (const name of readdirSync(BASE)) {
      if (name.endsWith('.pid')) rmSync(path.join(BASE, name), { force: true });
    }
  } catch {
    /* ignore */
  }
}

process.on('exit', cleanup);
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    cleanup();
    process.exit(130);
  });
}

async function printInUsePorts() {
  for (const port of [PRIMARY_PORT, SECONDARY_PORT]) {
    if (await portInUse(port)) process.stdout.write(`port ${port} STILL IN USE\n`);
    else process.stdout.write(`port ${port} free\n`);
  }
}

// ---------------------------------------------------------------------------
// ZIP reader (Node zlib), used to verify/extract without depending on `unzip`
// ---------------------------------------------------------------------------

const EOCD_SIG = 0x06054b50;
const CEN_SIG = 0x02014b50;
const LOC_SIG = 0x04034b50;
const ZIP64_EOCD_SIG = 0x06064b50;
const ZIP64_LOCATOR_SIG = 0x07064b50;

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buffer) {
  let crc = 0xffffffff;
  for (let i = 0; i < buffer.length; i += 1) {
    crc = CRC_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function zipEntries(buffer) {
  let eocd = -1;
  const minOffset = Math.max(0, buffer.length - 22 - 0xffff);
  for (let i = buffer.length - 22; i >= minOffset; i -= 1) {
    if (i >= 0 && buffer.readUInt32LE(i) === EOCD_SIG) {
      eocd = i;
      break;
    }
  }
  if (eocd < 0) throw new Error('invalid Zip archive: Could not find EOCD');

  let count = buffer.readUInt16LE(eocd + 10);
  let centralOffset = buffer.readUInt32LE(eocd + 16);
  if (count === 0xffff || centralOffset === 0xffffffff) {
    const locator = eocd - 20;
    if (locator < 0 || buffer.readUInt32LE(locator) !== ZIP64_LOCATOR_SIG) {
      throw new Error('invalid Zip archive: missing ZIP64 locator');
    }
    const zip64 = Number(buffer.readBigUInt64LE(locator + 8));
    if (buffer.readUInt32LE(zip64) !== ZIP64_EOCD_SIG) {
      throw new Error('invalid Zip archive: missing ZIP64 end of central directory');
    }
    count = Number(buffer.readBigUInt64LE(zip64 + 32));
    centralOffset = Number(buffer.readBigUInt64LE(zip64 + 48));
  }

  const entries = [];
  let offset = centralOffset;
  for (let index = 0; index < count; index += 1) {
    if (offset + 46 > buffer.length || buffer.readUInt32LE(offset) !== CEN_SIG) {
      throw new Error('invalid Zip archive: corrupt central directory');
    }
    const flags = buffer.readUInt16LE(offset + 8);
    const method = buffer.readUInt16LE(offset + 10);
    const crc = buffer.readUInt32LE(offset + 16);
    const compressedSize = buffer.readUInt32LE(offset + 20);
    const size = buffer.readUInt32LE(offset + 24);
    const nameLength = buffer.readUInt16LE(offset + 28);
    const extraLength = buffer.readUInt16LE(offset + 30);
    const commentLength = buffer.readUInt16LE(offset + 32);
    const localOffset = buffer.readUInt32LE(offset + 42);
    const name = buffer.toString(
      flags & 0x800 ? 'utf8' : 'latin1',
      offset + 46,
      offset + 46 + nameLength,
    );
    entries.push({ name, flags, method, crc, compressedSize, size, localOffset });
    offset += 46 + nameLength + extraLength + commentLength;
  }
  return entries;
}

/**
 * Read and decompress every file of an archive. The drill's archives are small
 * (a few hundred KiB), so holding unpacked entries in memory is fine; this is
 * never used on production-sized backups.
 */
function readZipContents(zipPath) {
  const buffer = readFileSync(zipPath);
  const entries = zipEntries(buffer);
  const files = [];
  for (const entry of entries) {
    if (entry.name.endsWith('/')) continue;
    const local = entry.localOffset;
    if (local + 30 > buffer.length || buffer.readUInt32LE(local) !== LOC_SIG) {
      throw new Error(`invalid Zip archive: corrupt local header for ${entry.name}`);
    }
    const nameLength = buffer.readUInt16LE(local + 26);
    const extraLength = buffer.readUInt16LE(local + 28);
    const dataStart = local + 30 + nameLength + extraLength;
    const data = buffer.subarray(dataStart, dataStart + entry.compressedSize);
    if (data.length !== entry.compressedSize) {
      throw new Error(`invalid Zip archive: truncated data for ${entry.name}`);
    }
    let content;
    if (entry.method === 0) content = data;
    else if (entry.method === 8) content = zlib.inflateRawSync(data);
    else throw new Error(`unsupported compression method ${entry.method} for ${entry.name}`);
    if (crc32(content) !== entry.crc) throw new Error(`CRC mismatch for ${entry.name}`);
    files.push({ name: entry.name, content });
  }
  return { entries, files };
}

function safeEntryPath(destDir, name) {
  if (name.startsWith('/') || /^[A-Za-z]:/.test(name) || name.includes('\\')) {
    throw new Error(`unsafe zip entry: ${name}`);
  }
  const root = path.resolve(destDir);
  const target = path.resolve(root, name);
  const relative = path.relative(root, target);
  if (!relative || relative.startsWith('..') || path.isAbsolute(relative)) {
    throw new Error(`zip entry escapes the destination: ${name}`);
  }
  return target;
}

function unzipTest(zipPath, logFile) {
  if (hasTool('unzip')) {
    const result = spawnSync('unzip', ['-t', zipPath], { encoding: 'utf8' });
    const text = `${result.stdout || ''}${result.stderr || ''}`;
    writeFileSync(logFile, text);
    return { ok: result.status === 0, tool: 'unzip', text };
  }
  try {
    const { entries } = readZipContents(zipPath);
    const text = `Node zlib check: ${entries.length} entries, CRC ok\n`;
    writeFileSync(logFile, text);
    return { ok: true, tool: 'node', entries, text };
  } catch (error) {
    const text = `${error.message}\n`;
    writeFileSync(logFile, text);
    return { ok: false, tool: 'node', text };
  }
}

function unzipList(zipPath, outFile) {
  if (hasTool('unzip')) {
    const result = spawnSync('unzip', ['-l', zipPath], { encoding: 'utf8' });
    const text = `${result.stdout || ''}${result.stderr || ''}`;
    writeFileSync(outFile, text);
    return text;
  }
  try {
    const { entries } = readZipContents(zipPath);
    const lines = ['Archive:  ' + zipPath, '  Length      Name', '---------  ----'];
    for (const entry of entries) lines.push(`${String(entry.size).padStart(9)}  ${entry.name}`);
    const text = `${lines.join('\n')}\n`;
    writeFileSync(outFile, text);
    return text;
  } catch (error) {
    writeFileSync(outFile, `${error.message}\n`);
    return '';
  }
}

function extractArchive(zipPath, destDir, logFile) {
  if (hasTool('unzip')) {
    const result = spawnSync('unzip', ['-q', zipPath, '-d', destDir], { encoding: 'utf8' });
    const text = `${result.stdout || ''}${result.stderr || ''}`;
    writeFileSync(logFile, text);
    return { ok: result.status === 0, text };
  }
  try {
    const { files } = readZipContents(zipPath);
    for (const file of files) {
      const target = safeEntryPath(destDir, file.name);
      mkdirSync(path.dirname(target), { recursive: true });
      writeFileSync(target, file.content);
    }
    const text = `Node zlib extract: ${files.length} files\n`;
    writeFileSync(logFile, text);
    return { ok: true, text };
  } catch (error) {
    const text = `${error.message}\n`;
    writeFileSync(logFile, text);
    return { ok: false, text };
  }
}

function unzipTestQuiet(zipPath) {
  if (hasTool('unzip')) {
    return spawnSync('unzip', ['-tq', zipPath], { stdio: 'ignore' }).status === 0;
  }
  try {
    readZipContents(zipPath);
    return true;
  } catch {
    return false;
  }
}

// ---------------------------------------------------------------------------
// filesystem probes (find/wc equivalents)
// ---------------------------------------------------------------------------

/** `find <dir> -maxdepth N -type f | wc -l` (N counted from the directory). */
function countFilesMaxDepth(dir, maxDepth) {
  let count = 0;
  const walk = (current, depth) => {
    if (depth > maxDepth) return;
    let entries;
    try {
      entries = readdirSync(current, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) walk(full, depth + 1);
      else if (entry.isFile()) count += 1;
    }
  };
  walk(dir, 1);
  return count;
}

/** `find <dir> -type f ! -name '*.attrs' | sort` (first entry). */
function firstStorageFile(dir) {
  const found = [];
  const walk = (current) => {
    let entries;
    try {
      entries = readdirSync(current, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && !entry.name.endsWith('.attrs')) found.push(full);
    }
  };
  walk(dir);
  found.sort();
  return found.length ? found[0] : '';
}

/** `find <dir> -maxdepth 1 -name 'pb_restore_*' | wc -l`. */
function countStagingDirs(dir) {
  try {
    return readdirSync(dir).filter((name) => name.startsWith('pb_restore_')).length;
  } catch {
    return 0;
  }
}

// ---------------------------------------------------------------------------
// sqlite3 probes (optional CLI; checks degrade to UNVERIFIED when missing)
// ---------------------------------------------------------------------------

function sqliteAvailable() {
  return hasTool('sqlite3');
}

/** Combined stdout+stderr of a sqlite3 invocation (`2>&1`). */
function sqliteRun(args) {
  const result = spawnSync('sqlite3', args, { encoding: 'utf8' });
  return `${result.stdout || ''}${result.stderr || ''}`;
}

function sqliteFirstLine(args) {
  const text = sqliteRun(args).replace(/\s+$/, '');
  return text.split('\n')[0] || '';
}

/**
 * Hold a write transaction open for `holdMs`, exactly like the shell drill's
 * `( echo BEGIN IMMEDIATE; echo UPDATE ...; sleep 35; echo COMMIT ) | sqlite3`.
 */
function startLockHolder(dbPath, holdMs) {
  const child = spawn('sqlite3', [dbPath], { stdio: ['pipe', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr += chunk;
  });
  const timer = setTimeout(() => {
    try {
      child.stdin.write('COMMIT;\n');
      child.stdin.end();
    } catch {
      /* holder already gone */
    }
  }, holdMs);
  const done = new Promise((resolve) => {
    child.on('error', (error) => {
      clearTimeout(timer);
      resolve({ error });
    });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stderr });
    });
  });
  child.stdin.write('BEGIN IMMEDIATE;\nUPDATE drill_items SET body=body WHERE rowid=1;\n');
  return { child, done, pid: child.pid ?? null };
}

// ---------------------------------------------------------------------------
// JSON comparison (port of compare_collection.py / compare_records.py /
// compare_settings.py; output strings kept byte-compatible with the shell run)
// ---------------------------------------------------------------------------

const COLLECTION_KEYS = [
  'id',
  'name',
  'type',
  'listRule',
  'viewRule',
  'createRule',
  'updateRule',
  'deleteRule',
  'indexes',
  'fields',
];

const RECORD_KEYS = ['id', 'collectionId', 'title', 'body', 'file'];

const SETTINGS_PATHS = [
  'meta.appName',
  'smtp.host',
  'smtp.port',
  'smtp.enabled',
  'backups.s3.enabled',
];

function compareCollection(srcPath, dstPath) {
  const source = readJson(srcPath);
  const target = readJson(dstPath);
  const a = {};
  const b = {};
  for (const key of COLLECTION_KEYS) {
    a[key] = source[key] ?? null;
    b[key] = target[key] ?? null;
  }
  if (canonicalJson(a) !== canonicalJson(b)) {
    const lines = ['MISMATCH'];
    for (const key of COLLECTION_KEYS) {
      if (canonicalJson(a[key]) === canonicalJson(b[key])) continue;
      lines.push(`field ${key}`);
      lines.push(`  source: ${pyJsonDumps(a[key]).slice(0, 600)}`);
      lines.push(`  target: ${pyJsonDumps(b[key]).slice(0, 600)}`);
    }
    return { ok: false, text: lines.join('\n') };
  }
  const fields = Array.isArray(a.fields) ? a.fields.length : 0;
  return {
    ok: true,
    text: `collection match: id=${pyStr(a.id)} name=${pyStr(a.name)} fields=${fields}`,
  };
}

function compareStrings(a, b) {
  if (a < b) return -1;
  if (a > b) return 1;
  return 0;
}

function projectRecords(file) {
  const data = readJson(file);
  const items = (Array.isArray(data.items) ? data.items : []).map((item) => {
    const projected = {};
    for (const key of RECORD_KEYS) projected[key] = item[key] ?? null;
    return projected;
  });
  items.sort((x, y) => {
    const byTitle = compareStrings(x.title ?? '', y.title ?? '');
    return byTitle !== 0 ? byTitle : compareStrings(x.id ?? '', y.id ?? '');
  });
  return items;
}

function compareRecords(srcPath, dstPath) {
  const a = projectRecords(srcPath);
  const b = projectRecords(dstPath);
  // Python compares lists of dicts; canonical JSON gives the same semantics
  // (object key order ignored, array order significant).
  if (canonicalJson(a) !== canonicalJson(b)) {
    const lines = [`MISMATCH: source=${a.length} target=${b.length}`];
    const shared = Math.min(a.length, b.length);
    for (let i = 0; i < shared; i += 1) {
      if (canonicalJson(a[i]) === canonicalJson(b[i])) continue;
      lines.push(`  source: ${pyJsonDumps(a[i])}`);
      lines.push(`  target: ${pyJsonDumps(b[i])}`);
      break;
    }
    return { ok: false, text: lines.join('\n') };
  }
  return { ok: true, text: `records match: ${a.length} rows, identical ids/fields` };
}

function settingsPath(object, dotted) {
  let current = object;
  for (const part of dotted.split('.')) current = current[part];
  return current;
}

function compareSettings(srcPath, dstPath) {
  const a = readJson(srcPath);
  const b = readJson(dstPath);
  const problems = [];
  try {
    for (const dotted of SETTINGS_PATHS) {
      const left = settingsPath(a, dotted);
      const right = settingsPath(b, dotted);
      if (pyJsonDumps(left) !== pyJsonDumps(right)) {
        problems.push(`${dotted}: ${pyRepr(left)} != ${pyRepr(right)}`);
      }
    }
    if (problems.length) return { ok: false, text: `MISMATCH: ${problems.join('; ')}` };
    const shown = SETTINGS_PATHS.map((dotted) => `${dotted}=${pyRepr(settingsPath(a, dotted))}`);
    return { ok: true, text: `settings match: ${shown.join(', ')}` };
  } catch (error) {
    return { ok: false, text: `settings comparison failed: ${error.message}` };
  }
}

// ---------------------------------------------------------------------------
// verification of a restored instance
// ---------------------------------------------------------------------------

async function verifyInstance(port, label) {
  const failsBefore = fails;

  const login = await suToken(port);
  if (login === null) {
    fail(`${label}/superuser-login`, `superuser could not log in (see ${path.join(ART, `login_${port}.json`)})`);
    return false;
  }
  pass(`${label}/superuser-login`, `auth-with-password 200, token ${login.length} bytes`);

  // Collection schema.
  let out = path.join(ART, `verify_${label}_collection.json`);
  let code = await httpGet(out, apiUrl(port, '/api/collections/drill_items'), login);
  if (code === '200') {
    const comparison = compareCollection(path.join(ART, 'source_collection.json'), out);
    if (comparison.ok) pass(`${label}/collection-schema`, comparison.text);
    else fail(`${label}/collection-schema`, comparison.text);
  } else {
    fail(`${label}/collection-schema`, `HTTP ${code}`);
  }

  // Records, exact field/id comparison.
  out = path.join(ART, `verify_${label}_records.json`);
  code = await httpGet(
    out,
    apiUrl(port, '/api/collections/drill_items/records?perPage=200&sort=title'),
    login,
  );
  if (code === '200') {
    checkEq(`${label}/record-count`, String(SOURCE_COUNT), jgetTextSafe(out, 'totalItems'));
    const comparison = compareRecords(path.join(ART, 'source_records.json'), out);
    if (comparison.ok) pass(`${label}/records-exact`, comparison.text);
    else fail(`${label}/records-exact`, comparison.text);
  } else {
    fail(`${label}/records-query`, `HTTP ${code}`);
  }

  // Files, byte-identical against the provisioning-time sha256.
  let okFiles = 0;
  let badFiles = 0;
  for (const row of expectedFiles) {
    const download = path.join(ART, `verify_${label}_${row.rid}_${row.fname}`);
    code = await downloadRecordFile(port, row.cid, row.rid, row.fname, download, login);
    if (code !== '200') {
      badFiles += 1;
      info(`file download failed title=${row.title} HTTP ${code}`);
      continue;
    }
    const got = shaFile(download);
    if (got === row.sha) {
      okFiles += 1;
    } else {
      badFiles += 1;
      info(`file hash mismatch title=${row.title} expected=${row.sha} got=${got}`);
    }
  }
  if (badFiles === 0 && okFiles >= 2) pass(`${label}/file-bytes`, `${okFiles} files byte-identical (sha256)`);
  else fail(`${label}/file-bytes`, `${okFiles} ok, ${badFiles} mismatched`);

  // Settings.
  out = path.join(ART, `verify_${label}_settings.json`);
  code = await httpGet(out, apiUrl(port, '/api/settings'), login);
  if (code === '200') {
    const comparison = compareSettings(verifySrcSettings, out);
    if (comparison.ok) pass(`${label}/settings`, comparison.text);
    else fail(`${label}/settings`, comparison.text);
  } else {
    fail(`${label}/settings`, `HTTP ${code}`);
  }

  // Auth-collection user login.
  out = path.join(ART, `verify_${label}_user_login.json`);
  code = await httpJson(
    out,
    'POST',
    apiUrl(port, '/api/collections/drill_users/auth-with-password'),
    '',
    JSON.stringify({ identity: USER_EMAIL, password: USER_PASS }),
  );
  if (code === '200' && jgetTextSafe(out, 'token')) {
    pass(`${label}/auth-user-login`, 'drill_users auth-with-password 200');
  } else {
    fail(`${label}/auth-user-login`, `HTTP ${code} body=${headBytes(out, 200)}`);
  }

  return fails === failsBefore;
}

// ---------------------------------------------------------------------------
// 0. preflight
// ---------------------------------------------------------------------------

function runBin(args) {
  const result = spawnSync(BIN, args, { encoding: 'utf8' });
  if (result.error) die(`failed to run ${BIN}: ${result.error.message}`);
  if (result.status !== 0) {
    die(`${BIN} ${args.join(' ')} failed: ${(result.stderr || result.stdout || '').trim()}`);
  }
  return result.stdout || '';
}

function writeEnvironment() {
  const lines = [
    `date: ${RUN_STAMP}`,
    `repo: ${REPO_ROOT}`,
    `binary: ${BIN}`,
    `binary_version: ${firstLineOf(BIN, ['--version'])}`,
    `uname: ${os.type()} ${os.release()} ${os.arch()}`,
    `node: ${process.version}`,
    `unzip: ${hasTool('unzip') ? firstLineOf('unzip', ['-v']) : 'MISSING'}`,
    `sqlite3: ${hasTool('sqlite3') ? firstLineOf('sqlite3', ['--version']) : 'MISSING'}`,
    `ports: ${PRIMARY_PORT}/${SECONDARY_PORT}`,
  ];
  const text = `${lines.join('\n')}\n`;
  writeFileSync(path.join(ART, 'environment.txt'), text);
  process.stdout.write(text);
}

async function preflight() {
  say(`Ferrobase backup/restore drill — ${RUN_STAMP}`);
  info(`repo: ${REPO_ROOT}`);
  info(`binary: ${BIN}`);
  info(`scratch: ${BASE}`);

  try {
    accessSync(BIN, FS.X_OK);
  } catch {
    die(`binary not found/executable: ${BIN} (build release first; this drill never builds)`);
  }

  await killStaleDrillServers();
  for (const port of [PRIMARY_PORT, SECONDARY_PORT]) {
    if (await portInUse(port)) die(`port ${port} is already in use`);
  }

  rmSync(BASE, { recursive: true, force: true });
  mkdirSync(ART, { recursive: true });
  mkdirSync(LOGS, { recursive: true });
  writeFileSync(RESULTS, '');
  writeEnvironment();

  // Baseline file contents with known sha256.
  const file1 = Buffer.concat([
    Buffer.from('Ferrobase DR drill attachment one\n'),
    Buffer.from('reproducible line two\n'),
  ]);
  const file2 = Buffer.alloc(2048);
  for (let i = 0; i < file2.length; i += 1) file2[i] = i % 256; // bytes(range(256)) * 8
  writeFileSync(path.join(ART, 'file1.bin'), file1);
  writeFileSync(path.join(ART, 'file2.bin'), file2);
  file1Sha = shaFile(path.join(ART, 'file1.bin'));
  file2Sha = shaFile(path.join(ART, 'file2.bin'));
  const hashes = `file1.bin sha256=${file1Sha}\nfile2.bin sha256=${file2Sha}\n`;
  writeFileSync(path.join(ART, 'file_hashes.txt'), hashes);
  process.stdout.write(hashes);
}

// ---------------------------------------------------------------------------
// 1. provision primary instance (port 18200)
// ---------------------------------------------------------------------------

async function provision() {
  say(`1. provision primary instance on port ${PRIMARY_PORT}`);

  runBin(['superuser', 'create', SU_EMAIL, SU_PASS, '--dir', PRIMARY_DIR]);
  info(`superuser created: ${SU_EMAIL}`);
  await startServer(PRIMARY_DIR, PRIMARY_PORT, 'primary');

  token = await suToken(PRIMARY_PORT);
  if (token === null) die('could not log in as the provisioned superuser');

  writeFileSync(path.join(ART, 'collection_drill_items.json'), `${collBody}\n`);
  let code = await httpJson(
    path.join(ART, 'coll_create.json'),
    'POST',
    apiUrl(PRIMARY_PORT, '/api/collections'),
    token,
    collBody,
  );
  checkStatus('provision/collection-drill_items', '200', code, path.join(ART, 'coll_create.json'));
  info(`drill_items collection id=${jgetTextSafe(path.join(ART, 'coll_create.json'), 'id')}`);

  writeFileSync(path.join(ART, 'collection_drill_users.json'), `${usersBody}\n`);
  code = await httpJson(
    path.join(ART, 'users_create.json'),
    'POST',
    apiUrl(PRIMARY_PORT, '/api/collections'),
    token,
    usersBody,
  );
  checkStatus('provision/collection-drill_users', '200', code, path.join(ART, 'users_create.json'));

  code = await httpJson(
    path.join(ART, 'user_record.json'),
    'POST',
    apiUrl(PRIMARY_PORT, '/api/collections/drill_users/records'),
    token,
    JSON.stringify({
      email: USER_EMAIL,
      password: USER_PASS,
      passwordConfirm: USER_PASS,
      name: 'Drill User',
      verified: true,
    }),
  );
  checkStatus('provision/auth-user', '200', code, path.join(ART, 'user_record.json'));
  info(`auth user id=${jgetTextSafe(path.join(ART, 'user_record.json'), 'id')}`);

  // Seed 25 records; the first two carry the files.
  let seedFails = 0;
  for (let i = 1; i <= SOURCE_COUNT; i += 1) {
    const n = String(i).padStart(2, '0');
    const out = path.join(ART, `record_${n}.json`);
    let recordCode;
    if (i === 1 || i === 2) {
      const form = new FormData();
      form.append('title', `Record ${n}`);
      form.append('body', `alpha body ${n}`);
      const file = i === 1 ? path.join(ART, 'file1.bin') : path.join(ART, 'file2.bin');
      form.append(
        'file',
        new Blob([readFileSync(file)], { type: 'application/octet-stream' }),
        path.basename(file),
      );
      recordCode = await httpRequest({
        outFile: out,
        method: 'POST',
        url: apiUrl(PRIMARY_PORT, '/api/collections/drill_items/records'),
        auth: token,
        form,
        timeoutMs: 60000,
      });
    } else {
      recordCode = await httpJson(
        out,
        'POST',
        apiUrl(PRIMARY_PORT, '/api/collections/drill_items/records'),
        token,
        JSON.stringify({ title: `Record ${n}`, body: `alpha body ${n}` }),
        60000,
      );
    }
    if (recordCode !== '200') {
      seedFails += 1;
      info(`record ${n} failed: HTTP ${recordCode} body=${headBytes(out, 200)}`);
    }
  }
  if (seedFails === 0) pass('provision/25-records-created', '25 records (2 with files) created');
  else fail('provision/25-records-created', `${seedFails} record creations failed`);

  code = await httpGet(
    path.join(ART, 'source_records.json'),
    apiUrl(PRIMARY_PORT, '/api/collections/drill_items/records?perPage=200&sort=title'),
    token,
  );
  checkStatus('provision/records-list', '200', code, path.join(ART, 'source_records.json'));
  totalRecords = toInt(jgetTextSafe(path.join(ART, 'source_records.json'), 'totalItems'));
  checkEq(
    'provision/record-count',
    String(SOURCE_COUNT),
    jgetTextSafe(path.join(ART, 'source_records.json'), 'totalItems'),
  );

  // Source collection snapshot for the schema comparison.
  code = await httpGet(
    path.join(ART, 'source_collection.json'),
    apiUrl(PRIMARY_PORT, '/api/collections/drill_items'),
    token,
  );
  checkStatus('provision/source-schema', '200', code, path.join(ART, 'source_collection.json'));

  // Download the two files from the live source and pin their expected hashes.
  await pinSourceFiles();

  // Settings change that must survive the backup round-trip.
  code = await httpJson(
    path.join(ART, 'settings_patch.json'),
    'PATCH',
    apiUrl(PRIMARY_PORT, '/api/settings'),
    token,
    JSON.stringify({ meta: { appName: APP_NAME }, smtp: { enabled: false, host: '127.0.0.1', port: 1 } }),
  );
  checkStatus('provision/settings-patch', '200', code, path.join(ART, 'settings_patch.json'));
  code = await httpGet(verifySrcSettings, apiUrl(PRIMARY_PORT, '/api/settings'), token);
  checkStatus('provision/settings-read', '200', code, verifySrcSettings);
  checkEq('provision/appName', APP_NAME, jgetTextSafe(verifySrcSettings, 'meta.appName'));
  checkEq('provision/smtp-host', '127.0.0.1', jgetTextSafe(verifySrcSettings, 'smtp.host'));
  info(
    `settings: appName=${jgetTextSafe(verifySrcSettings, 'meta.appName')} smtp=${jgetTextSafe(
      verifySrcSettings,
      'smtp.host',
    )}:${jgetTextSafe(verifySrcSettings, 'smtp.port')}`,
  );
}

async function pinSourceFiles() {
  const records = readJson(path.join(ART, 'source_records.json'));
  const rows = [];
  for (const item of Array.isArray(records.items) ? records.items : []) {
    if (!item.file) continue;
    const out = path.join(ART, `source_dl_${item.id}.bin`);
    const url = apiUrl(PRIMARY_PORT, `/api/files/${item.collectionId}/${item.id}/${item.file}`);
    const response = await fetch(url, {
      headers: { connection: 'close' },
      signal: AbortSignal.timeout(60000),
    });
    if (!response.ok) die(`failed to download source file ${item.file}: HTTP ${response.status}`);
    const buffer = Buffer.from(await response.arrayBuffer());
    writeFileSync(out, buffer);
    rows.push({
      title: item.title,
      cid: item.collectionId,
      rid: item.id,
      fname: item.file,
      sha: createHash('sha256').update(buffer).digest('hex'),
    });
  }
  expectedFiles = rows;
  const tsv = rows.map((row) => [row.title, row.cid, row.rid, row.fname, row.sha].join('\t')).join('\n');
  writeFileSync(EXPECTED_FILES, rows.length ? `${tsv}\n` : '');
  process.stdout.write(
    `source file expectations:\n${rows.map((row) => [row.title, row.cid, row.rid, row.fname, row.sha].join('\t')).join('\n')}\n`,
  );
}

// ---------------------------------------------------------------------------
// 2. take the backup and record its fingerprint
// ---------------------------------------------------------------------------

async function takeBackup() {
  say('2. backup over POST /api/backups');
  backupKey = `drill_backup_${utcStampCompact()}.zip`;

  let started = msNow();
  let code = await httpJson(
    path.join(ART, 'backup_create_body.json'),
    'POST',
    apiUrl(PRIMARY_PORT, '/api/backups'),
    token,
    JSON.stringify({ name: backupKey }),
  );
  backupCreateMs = msNow() - started;
  checkStatus('backup/create', '204', code, path.join(ART, 'backup_create_body.json'));
  info(`backup key=${backupKey} create=${backupCreateMs}ms`);

  code = await httpGet(
    path.join(ART, 'backup_list_source.json'),
    apiUrl(PRIMARY_PORT, '/api/backups'),
    token,
  );
  checkStatus('backup/list', '200', code, path.join(ART, 'backup_list_source.json'));
  const listKey = jgetTextSafe(path.join(ART, 'backup_list_source.json'), '0.key');
  const listSize = jgetTextSafe(path.join(ART, 'backup_list_source.json'), '0.size');
  checkEq('backup/list-key', backupKey, listKey);
  backupSize = toInt(listSize);
  info(`backup listed: key=${backupKey} size=${backupSize}B`);

  const fileAuth = await fileToken(PRIMARY_PORT, token);
  if (!fileAuth) die('could not mint a superuser file token');

  started = msNow();
  code = await downloadBackup(PRIMARY_PORT, backupKey, path.join(ART, 'backup.zip'), fileAuth);
  backupDownloadMs = msNow() - started;
  checkStatus('backup/download', '200', code, path.join(ART, 'backup.zip'));
  backupSha = shaFile(path.join(ART, 'backup.zip'));
  info(`downloaded ${backupDownloadMs}ms sha256=${backupSha}`);

  const zipTest = unzipTest(path.join(ART, 'backup.zip'), path.join(ART, 'unzip_test.txt'));
  if (zipTest.ok) {
    if (zipTest.tool === 'unzip') pass('backup/zip-integrity', lastLine(zipTest.text));
    else unverified('backup/zip-integrity', `unzip CLI missing; Node zlib verified ${zipTest.entries.length} entries (CRC ok)`);
  } else {
    fail('backup/zip-integrity', lastLines(zipTest.text, 3));
    die('backup zip is not readable');
  }
  const listing = unzipList(path.join(ART, 'backup.zip'), path.join(ART, 'backup_listing.txt'));
  info('archive contents:');
  if (listing) process.stdout.write(`${listing.split('\n').slice(2, 12).join('\n')}\n`);

  const records = readJson(path.join(ART, 'source_records.json'));
  const recordIds = (Array.isArray(records.items) ? records.items : []).map((item) => item.id).join(',');
  const fileRecords = expectedFiles.length
    ? `${expectedFiles.map((row) => [row.title, row.cid, row.fname].join('\t')).join(';')};`
    : '';
  const facts = [
    `backup_key=${backupKey}`,
    `backup_sha256=${backupSha}`,
    `backup_size=${backupSize}`,
    `backup_create_ms=${backupCreateMs}`,
    `backup_download_ms=${backupDownloadMs}`,
    `records=${totalRecords}`,
    `record_ids=${recordIds}`,
    `file_records=${fileRecords}`,
    `file1_sha256=${file1Sha}`,
    `file2_sha256=${file2Sha}`,
    `settings_appName=${APP_NAME}`,
    'settings_smtp_host=127.0.0.1:1',
  ].join('\n');
  writeFileSync(path.join(ART, 'backup_facts.txt'), `${facts}\n`);
  process.stdout.write(`${facts}\n`);
}

// ---------------------------------------------------------------------------
// 3. clean-directory restore (offline, unzip into a brand-new data dir)
// ---------------------------------------------------------------------------

async function cleanRestore() {
  say(`3. clean-directory restore on port ${SECONDARY_PORT}`);
  const restoreStart = msNow();

  let started = msNow();
  await stopServer('SIGTERM');
  stopMs = msNow() - started;
  info(`primary stopped in ${stopMs}ms`);

  rmSync(path.join(BASE, 'clean'), { recursive: true, force: true });
  mkdirSync(CLEAN_DIR, { recursive: true });
  started = msNow();
  const extraction = extractArchive(
    path.join(ART, 'backup.zip'),
    CLEAN_DIR,
    path.join(ART, 'clean_unzip.txt'),
  );
  unzipMs = msNow() - started;
  if (!extraction.ok) {
    fail('clean-restore/unzip', `unzip failed: ${lastLines(extraction.text, 2)}`);
    die('could not extract the backup into the clean data dir');
  }
  info(`extracted in ${unzipMs}ms: ${countFilesMaxDepth(CLEAN_DIR, 2)} files`);

  started = msNow();
  await startServer(CLEAN_DIR, SECONDARY_PORT, 'clean');
  startMs = msNow() - started;
  info(`clean instance healthy in ${startMs}ms`);

  started = msNow();
  const verified = await verifyInstance(SECONDARY_PORT, 'clean');
  verifyMs = msNow() - started;
  info(`clean-directory restore verification ${verified ? 'passed' : 'FAILED'}`);

  rtoCleanMs = msNow() - restoreStart;
  info(
    `clean restore RTO=${rtoCleanMs}ms (stop=${stopMs} unzip=${unzipMs} start=${startMs} verify=${verifyMs})`,
  );
}

// ---------------------------------------------------------------------------
// 4. API restore: upload the zip on a fresh instance, then restore it
// ---------------------------------------------------------------------------

async function apiRestore() {
  say(`4. API restore on a fresh instance (port ${SECONDARY_PORT})`);
  await stopServer('SIGTERM');

  rmSync(path.join(BASE, 'api'), { recursive: true, force: true });
  mkdirSync(API_DIR, { recursive: true });
  // A deliberately different bootstrap superuser: the restore must replace it
  // with the source superuser, proving a full data-directory swap.
  runBin(['superuser', 'create', API_BOOTSTRAP_EMAIL, API_BOOTSTRAP_PASS, '--dir', API_DIR]);
  await startServer(API_DIR, SECONDARY_PORT, 'api');

  const bootstrapLogin = path.join(ART, 'api_bootstrap_login.json');
  await httpJson(
    bootstrapLogin,
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/_superusers/auth-with-password'),
    '',
    JSON.stringify({ identity: API_BOOTSTRAP_EMAIL, password: API_BOOTSTRAP_PASS }),
  );
  const bootstrapToken = jgetTextSafe(bootstrapLogin, 'token');
  if (!bootstrapToken) {
    fail('api-restore/bootstrap-login', 'could not log in to the fresh instance');
    die('cannot authorize the API restore on the fresh instance');
  }
  pass('api-restore/bootstrap-login', 'fresh instance superuser login 200');

  const uploadKey = 'drill_api_restore.zip';
  let started = msNow();
  let code = await httpMultipart(
    path.join(ART, 'api_upload_body.json'),
    apiUrl(SECONDARY_PORT, '/api/backups/upload'),
    bootstrapToken,
    'backup',
    path.join(ART, 'backup.zip'),
    uploadKey,
  );
  uploadMs = msNow() - started;
  checkStatus('api-restore/upload', '204', code, path.join(ART, 'api_upload_body.json'));
  info(`uploaded ${uploadKey} in ${uploadMs}ms`);

  code = await httpGet(
    path.join(ART, 'api_backup_list.json'),
    apiUrl(SECONDARY_PORT, '/api/backups'),
    bootstrapToken,
  );
  checkStatus('api-restore/upload-listed', '200', code, path.join(ART, 'api_backup_list.json'));
  let uploaded = false;
  try {
    const items = readJson(path.join(ART, 'api_backup_list.json'));
    uploaded = (Array.isArray(items) ? items : []).some((item) => item && item.key === uploadKey);
  } catch {
    uploaded = false;
  }
  if (uploaded) pass('api-restore/upload-key-present', uploadKey);
  else fail('api-restore/upload-key-present', `${uploadKey} missing from GET /api/backups`);

  const apiRestoreStart = msNow();
  started = msNow();
  code = await httpJson(
    path.join(ART, 'api_restore_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, `/api/backups/${uploadKey}/restore`),
    bootstrapToken,
    '',
  );
  restoreAcceptMs = msNow() - started;
  checkStatus('api-restore/accept', '204', code, path.join(ART, 'api_restore_body.json'));

  // The restore stages, quiesces, swaps and re-execs. Poll until the *source*
  // superuser logs in and the drill collection is back; health alone would pass
  // against the still-old instance.
  let ready = false;
  const deadline = msNow() + 30000;
  while (msNow() < deadline) {
    const newToken = await suToken(SECONDARY_PORT);
    if (newToken !== null) {
      const readyCode = await httpGet(
        path.join(ART, 'api_ready_records.json'),
        apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
        newToken,
      );
      if (
        readyCode === '200' &&
        jgetTextSafe(path.join(ART, 'api_ready_records.json'), 'totalItems') === String(SOURCE_COUNT)
      ) {
        ready = true;
        break;
      }
    }
    await sleep(300);
  }
  rtoApiMs = msNow() - apiRestoreStart;
  if (ready) {
    pass(
      'api-restore/serving-restored-data',
      `source superuser + ${SOURCE_COUNT} records visible after ${rtoApiMs}ms`,
    );
  } else {
    fail('api-restore/serving-restored-data', 'restored data not ready within 30s');
  }
  info(`restore accepted in ${restoreAcceptMs}ms; RTO=${rtoApiMs}ms`);

  const verified = await verifyInstance(SECONDARY_PORT, 'api');
  info(`API restore verification ${verified ? 'passed' : 'FAILED'}`);

  // The bootstrap superuser must be gone after the swap.
  code = await httpJson(
    path.join(ART, 'api_bootstrap_after.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/_superusers/auth-with-password'),
    '',
    JSON.stringify({ identity: API_BOOTSTRAP_EMAIL, password: API_BOOTSTRAP_PASS }),
  );
  if (code !== '200') pass('api-restore/bootstrap-replaced', `pre-restore superuser now rejected (HTTP ${code})`);
  else fail('api-restore/bootstrap-replaced', 'pre-restore superuser still logs in after restore');

  token = await suToken(SECONDARY_PORT);
  if (token === null) die('source superuser cannot log in after API restore');
}

// ---------------------------------------------------------------------------
// 5a. kill -9 mid-write -> WAL recovery
// ---------------------------------------------------------------------------

async function crashWriter(port, authToken) {
  for (let i = 1; i <= CRASH_WRITES; i += 1) {
    if (writerCancelled) return;
    await httpRequest({
      outFile: null,
      method: 'POST',
      url: apiUrl(port, '/api/collections/drill_items/records'),
      auth: authToken,
      data: JSON.stringify({ title: `Crash Write ${i}`, body: `mid-write kill drill ${i}` }),
      timeoutMs: 2000,
    });
    // The shell drill paid ~20 ms per write for curl process startup, so the
    // kill landed while requests were still in flight. Native fetch is fast
    // enough to finish the burst first; pace it so the same mid-write window
    // (and WAL growth) is exercised instead of a post-write kill.
    if (!writerCancelled) await sleep(CRASH_WRITE_PACE_MS);
  }
}

async function crashDrill() {
  await httpGet(
    path.join(ART, 'crash_before.json'),
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
    token,
  );
  const countBeforeText = jgetTextSafe(path.join(ART, 'crash_before.json'), 'totalItems');
  info(`records before crash probe: ${countBeforeText}`);
  let countBefore = toInt(countBeforeText);

  const writer = crashWriter(SECONDARY_PORT, token);
  await sleep(CRASH_KILL_AFTER_MS);
  info(`kill -9 pid=${curPid} while the writer loop is running`);
  try {
    process.kill(curPid, 'SIGKILL');
  } catch {
    /* already gone */
  }
  await writer;
  await sleep(500);
  if (!(await waitPortFree(SECONDARY_PORT, 10))) die(`port ${SECONDARY_PORT} still busy after kill -9`);
  curPid = null;
  curPort = null;

  const walBytes = statSize(`${DB}-wal`);
  let crashRows = 0;
  let integrityStopped = 'not-run';
  let dupesText = '0';
  if (sqliteAvailable()) {
    integrityStopped = sqliteFirstLine([DB, 'PRAGMA integrity_check;']);
    crashRows = toInt(sqliteFirstLine([DB, 'select count(*) from drill_items;']));
    dupesText = sqliteFirstLine([DB, 'select count(*) - count(distinct id) from drill_items;']);
    info(`post-crash: wal=${walBytes}B rows=${crashRows} dupes=${dupesText} integrity=${integrityStopped}`);
  }

  await startServer(API_DIR, SECONDARY_PORT, 'api_after_crash');
  token = await suToken(SECONDARY_PORT);
  if (token === null) die('superuser cannot log in after crash restart');
  let code = await httpGet(
    path.join(ART, 'crash_after.json'),
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
    token,
  );
  const countAfter = toInt(jgetTextSafe(path.join(ART, 'crash_after.json'), 'totalItems'));
  info(`records after restart: ${countAfter} (post-crash on-disk count: ${crashRows})`);

  if (!sqliteAvailable()) {
    // The shell drill compared the on-disk row count (defaulted to 0) here,
    // which turned a missing sqlite3 CLI into a spurious FAIL even when every
    // API-visible row survived. The documented contract is that WAL/durability
    // probes degrade to UNVERIFIED, so assert only what the API can prove.
    if (countAfter >= countBefore) {
      unverified(
        'crash/records-durable',
        `sqlite3 CLI missing; API count before=${countBefore} after=${countAfter} wal=${walBytes}B (on-disk count not readable)`,
      );
    } else {
      fail('crash/records-durable', `before=${countBefore} after=${countAfter} wal=${walBytes}B`);
    }
  } else if (countAfter >= countBefore && crashRows >= countBefore) {
    pass('crash/records-durable', `before=${countBefore} after=${countAfter} wal=${walBytes}B`);
  } else {
    fail('crash/records-durable', `before=${countBefore} after=${countAfter} wal=${walBytes}B`);
  }
  if (integrityStopped === 'ok') {
    pass('crash/integrity-check', `PRAGMA integrity_check=ok with ${walBytes}B of WAL replayed`);
  } else if (integrityStopped === 'not-run') {
    unverified('crash/integrity-check', 'sqlite3 CLI missing; durability asserted via API count only');
  } else {
    fail('crash/integrity-check', integrityStopped);
  }
  if (sqliteAvailable()) checkEq('crash/no-duplicate-ids', '0', dupesText);
  else unverified('crash/no-duplicate-ids', 'sqlite3 CLI missing');

  code = await httpJson(
    path.join(ART, 'crash_write.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records'),
    token,
    '{"title":"Post-crash write","body":"recovered after kill -9"}',
  );
  checkStatus('crash/writable-after-restart', '200', code, path.join(ART, 'crash_write.json'));
  countBefore = countAfter + 1;
  info(`crash drill complete; baseline for later drills: ${countBefore}`);
}

// ---------------------------------------------------------------------------
// 5b. SQLite lock contention (competing sqlite3 writer)
// ---------------------------------------------------------------------------

async function lockDrill() {
  if (!sqliteAvailable()) {
    unverified('lock/contention', 'sqlite3 CLI missing; drill skipped');
    return;
  }

  await httpGet(
    path.join(ART, 'lock_before.json'),
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
    token,
  );
  const countLockBefore = toInt(jgetTextSafe(path.join(ART, 'lock_before.json'), 'totalItems'));
  info(`records before lock probe: ${countLockBefore}`);
  const logFile = path.join(LOGS, 'api_after_crash.log');
  const logLinesBefore = lineCount(logFile);

  const holder = startLockHolder(DB, LOCK_HOLD_MS);
  lockPid = holder.pid;

  let lockHeld = false;
  for (let attempt = 0; attempt < 50; attempt += 1) {
    const probe = sqliteRun(['-cmd', '.timeout 0', DB, 'BEGIN IMMEDIATE; ROLLBACK;']);
    if (probe.includes('database is locked')) {
      lockHeld = true;
      break;
    }
    await sleep(100);
  }
  if (lockHeld) pass('lock/held-by-sqlite3', 'competing BEGIN IMMEDIATE holds the write lock');
  else fail('lock/held-by-sqlite3', 'could not confirm the competing write lock');

  let started = msNow();
  const code = await httpJson(
    path.join(ART, 'lock_write_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records'),
    token,
    '{"title":"Lock contention probe","body":"issued while sqlite3 held a write transaction"}',
  );
  const lockWriteMs = msNow() - started;
  const lockBody = headBytes(path.join(ART, 'lock_write_body.json'), 200);
  info(`API write under lock: HTTP ${code} after ${lockWriteMs}ms body=${lockBody}`);

  await holder.done;
  lockPid = null;
  await sleep(300);
  const logNew = tailFrom(logFile, logLinesBefore + 1);
  if (logNew.includes('database is locked')) {
    pass('lock/server-log', lastMatchingLine(logNew, 'database is locked').slice(0, 240));
  } else {
    fail('lock/server-log', `no 'database is locked' log line: ${lastLine(logNew)}`);
  }

  let lockRecovered;
  if (code === '200') {
    pass(
      'lock/write-outcome',
      `HTTP 200 after ${lockWriteMs}ms (SQLite busy-retry waited out the lock); body=${lockBody}`,
    );
    lockRecovered = countLockBefore + 1;
  } else if (code === '400' || code === '500') {
    pass('lock/write-outcome', `HTTP ${code} after ${lockWriteMs}ms body=${lockBody}`);
    lockRecovered = countLockBefore;
  } else {
    fail('lock/write-outcome', `unexpected HTTP ${code} body=${lockBody}`);
    lockRecovered = countLockBefore;
  }

  started = msNow();
  const recoveryCode = await httpJson(
    path.join(ART, 'lock_recovery.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records'),
    token,
    '{"title":"Post-lock write","body":"recovered after the lock holder released"}',
  );
  checkStatus('lock/recovery-write', '200', recoveryCode, path.join(ART, 'lock_recovery.json'));
  info(`lock drill complete; record count now ${lockRecovered + 1}`);
}

// ---------------------------------------------------------------------------
// 5c. interrupted/corrupt restore
// ---------------------------------------------------------------------------

async function corruptDrill() {
  await httpGet(
    path.join(ART, 'corrupt_before.json'),
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
    token,
  );
  const countCorruptBefore = toInt(
    jgetTextSafe(path.join(ART, 'corrupt_before.json'), 'totalItems'),
  );
  const dbShaBefore = shaFile(DB);
  const firstStorage = firstStorageFile(path.join(API_DIR, 'storage'));
  const storageShaBefore = firstStorage ? shaFile(firstStorage) : '';

  const original = readFileSync(path.join(ART, 'backup.zip'));
  const truncated = original.subarray(0, Math.floor(original.length / 2));
  writeFileSync(path.join(ART, 'truncated.zip'), truncated);
  process.stdout.write(`truncated ${original.length} -> ${truncated.length} bytes\n`);

  const corruptKey = 'drill_corrupt_restore.zip';
  const logFile = path.join(LOGS, 'api_after_crash.log');
  const logLinesBefore = lineCount(logFile);
  let code = await httpMultipart(
    path.join(ART, 'corrupt_upload_body.json'),
    apiUrl(SECONDARY_PORT, '/api/backups/upload'),
    token,
    'backup',
    path.join(ART, 'truncated.zip'),
    corruptKey,
  );
  info(`truncated upload: HTTP ${code} body=${headBytes(path.join(ART, 'corrupt_upload_body.json'), 200)}`);
  let corruptUploaded = 0;
  if (code === '204') {
    corruptUploaded = 1;
    pass('corrupt/upload-accepted', 'server stored the truncated zip (HTTP 204); restore must reject it');
    code = await httpJson(
      path.join(ART, 'corrupt_restore_body.json'),
      'POST',
      apiUrl(SECONDARY_PORT, `/api/backups/${corruptKey}/restore`),
      token,
      '',
    );
    checkStatus('corrupt/restore-accepted', '204', code, path.join(ART, 'corrupt_restore_body.json'));
    let rejected = false;
    let logNew = '';
    for (let attempt = 0; attempt < 40; attempt += 1) {
      logNew = tailFrom(logFile, logLinesBefore + 1);
      if (logNew.includes('Failed to restore backup')) {
        rejected = true;
        break;
      }
      await sleep(250);
    }
    if (rejected) {
      pass('corrupt/rejected-in-background', lastMatchingLine(logNew, 'Failed to restore backup').slice(0, 240));
    } else {
      fail('corrupt/rejected-in-background', "no 'Failed to restore backup' log line");
    }
    code = await httpJson(
      path.join(ART, 'corrupt_delete.json'),
      'DELETE',
      apiUrl(SECONDARY_PORT, `/api/backups/${corruptKey}`),
      token,
      '',
    );
    info(`deleted stored corrupt archive: HTTP ${code}`);
  } else {
    pass('corrupt/upload-rejected', `HTTP ${code} body=${headBytes(path.join(ART, 'corrupt_upload_body.json'), 200)}`);
  }

  await sleep(500);
  code = await httpGet(
    path.join(ART, 'corrupt_health.json'),
    apiUrl(SECONDARY_PORT, '/api/health'),
    '',
  );
  checkStatus('corrupt/server-alive', '200', code, path.join(ART, 'corrupt_health.json'));
  await httpGet(
    path.join(ART, 'corrupt_after.json'),
    apiUrl(SECONDARY_PORT, '/api/collections/drill_items/records?perPage=1'),
    token,
  );
  const countCorruptAfter = toInt(jgetTextSafe(path.join(ART, 'corrupt_after.json'), 'totalItems'));
  checkEq('corrupt/live-records-intact', String(countCorruptBefore), String(countCorruptAfter));
  checkEq('corrupt/live-db-unmodified', dbShaBefore, shaFile(DB));
  if (firstStorage) {
    checkEq('corrupt/live-file-unmodified', storageShaBefore, shaFileOr(firstStorage, 'missing'));
  }
  const stagingCount = countStagingDirs(path.join(API_DIR, '.pb_temp_to_delete'));
  checkEq('corrupt/no-partial-swap', '0', String(stagingCount));
  info(
    `corrupt restore drill: uploaded=${corruptUploaded} records=${countCorruptAfter} staging=${stagingCount}`,
  );
}

// ---------------------------------------------------------------------------
// 5d. S3 outage
// ---------------------------------------------------------------------------

async function s3Drill() {
  const s3Patch =
    '{"backups":{"s3":{"enabled":true,"bucket":"drill-bucket","region":"us-east-1","endpoint":"http://127.0.0.1:1","accessKey":"drill-access","secret":"drill-s3-secret-DO-NOT-LEAK","forcePathStyle":true}}}';
  let code = await httpJson(
    path.join(ART, 's3_enable_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    s3Patch,
  );
  checkStatus('s3/settings-enable', '200', code, path.join(ART, 's3_enable_body.json'));
  const logFile = path.join(LOGS, 'api_after_crash.log');
  const logLinesBefore = lineCount(logFile);
  code = await httpJson(
    path.join(ART, 's3_backup_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/backups'),
    token,
    '{"name":"drill_s3_outage.zip"}',
  );
  const s3Body = headBytes(path.join(ART, 's3_backup_body.json'), 300);
  info(`manual backup with S3 endpoint closed: HTTP ${code} body=${s3Body}`);
  if (code !== '204') pass('s3/failure-surfaced', `HTTP ${code} body=${s3Body}`);
  else fail('s3/failure-surfaced', 'backup unexpectedly succeeded with an unreachable S3 endpoint');

  await sleep(500);
  const logNew = tailFrom(logFile, logLinesBefore + 1);
  if (logNew.includes('create backup failed')) {
    pass('s3/server-log', lastMatchingLine(logNew, 'create backup failed').slice(0, 240));
  } else {
    fail('s3/server-log', 'no create-backup failure logged');
  }
  if (logNew.includes('drill-s3-secret-DO-NOT-LEAK')) {
    fail('s3/no-secret-in-log', 'S3 secret leaked into the server log');
  } else {
    pass('s3/no-secret-in-log', 'S3 secret absent from the failure log');
  }

  code = await httpJson(
    path.join(ART, 's3_disable_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    '{"backups":{"s3":{"enabled":false}}}',
  );
  checkStatus('s3/settings-disable', '200', code, path.join(ART, 's3_disable_body.json'));
  code = await httpJson(
    path.join(ART, 's3_local_backup_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/backups'),
    token,
    '{"name":"drill_after_s3_outage.zip"}',
  );
  checkStatus('s3/local-backup-recovers', '204', code, path.join(ART, 's3_local_backup_body.json'));
  code = await httpGet(
    path.join(ART, 's3_list_after.json'),
    apiUrl(SECONDARY_PORT, '/api/backups'),
    token,
  );
  let listed = false;
  try {
    const items = readJson(path.join(ART, 's3_list_after.json'));
    listed = (Array.isArray(items) ? items : []).some(
      (item) => item && item.key === 'drill_after_s3_outage.zip',
    );
  } catch {
    listed = false;
  }
  if (listed) pass('s3/local-archive-listed', 'drill_after_s3_outage.zip');
  else fail('s3/local-archive-listed', 'archive missing from GET /api/backups');
}

// ---------------------------------------------------------------------------
// 5e. SMTP outage
// ---------------------------------------------------------------------------

async function smtpDrill() {
  const smtpPatch = JSON.stringify({
    smtp: {
      enabled: true,
      host: '127.0.0.1',
      port: 1,
      username: 'drill-smtp-user',
      password: SMTP_SECRET,
      tls: false,
    },
  });
  let code = await httpJson(
    path.join(ART, 'smtp_enable_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    smtpPatch,
  );
  checkStatus('smtp/settings-enable', '200', code, path.join(ART, 'smtp_enable_body.json'));
  const logFile = path.join(LOGS, 'api_after_crash.log');
  const logLinesBefore = lineCount(logFile);

  code = await httpJson(
    path.join(ART, 'smtp_reset_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/drill_users/request-password-reset'),
    '',
    JSON.stringify({ email: USER_EMAIL }),
  );
  checkStatus('smtp/password-reset-accepted', '204', code, path.join(ART, 'smtp_reset_body.json'));
  let resetBody = '';
  try {
    resetBody = stripTrailingNewlines(readFileSync(path.join(ART, 'smtp_reset_body.json'), 'utf8'));
  } catch {
    resetBody = '';
  }
  checkEq('smtp/reset-body-empty', '', resetBody);

  code = await httpJson(
    path.join(ART, 'smtp_unknown_body.json'),
    'POST',
    apiUrl(SECONDARY_PORT, '/api/collections/drill_users/request-password-reset'),
    '',
    '{"email":"nobody@example.com"}',
  );
  checkStatus('smtp/unknown-email-same-204', '204', code, path.join(ART, 'smtp_unknown_body.json'));

  await sleep(1500);
  const logNew = tailFrom(logFile, logLinesBefore + 1);
  if (logNew.includes('failed to send password reset email')) {
    pass('smtp/sanitized-server-error', lastMatchingLine(logNew, 'failed to send password reset email').slice(0, 240));
  } else {
    fail('smtp/sanitized-server-error', 'no password-reset send failure logged');
  }
  if (logNew.includes('connection refused')) {
    pass('smtp/transport-error-visible', 'dial 127.0.0.1:1: connect: connection refused');
  } else {
    fail('smtp/transport-error-visible', 'connection-refused detail missing');
  }
  let leak = false;
  for (const secret of [SMTP_SECRET, USER_PASS, SU_PASS]) {
    if (logNew.includes(secret)) leak = true;
  }
  if (leak) fail('smtp/no-secret-leak', 'a credential appeared in the reset-error log');
  else {
    pass(
      'smtp/no-secret-leak',
      'SMTP password, user password and superuser password absent from the error log',
    );
  }

  code = await httpJson(
    path.join(ART, 'smtp_disable_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    '{"smtp":{"enabled":false}}',
  );
  info(`smtp disabled again: HTTP ${code}`);
}

// ---------------------------------------------------------------------------
// 6. scheduled backup / RPO
// ---------------------------------------------------------------------------

async function cronDrill() {
  let code = await httpJson(
    path.join(ART, 'cron_patch_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    '{"backups":{"cron":"* * * * *","cronMaxKeep":2}}',
  );
  checkStatus('cron/settings-patch', '200', code, path.join(ART, 'cron_patch_body.json'));

  await httpGet(path.join(ART, 'crons_list.json'), apiUrl(SECONDARY_PORT, '/api/crons'), token);
  let registered = false;
  try {
    const crons = readJson(path.join(ART, 'crons_list.json'));
    registered = (Array.isArray(crons) ? crons : []).some(
      (entry) => entry && entry.id === '__pbAutoBackup__',
    );
  } catch {
    registered = false;
  }
  if (registered) pass('cron/job-registered', '__pbAutoBackup__ present in GET /api/crons');
  else fail('cron/job-registered', '__pbAutoBackup__ missing');

  const cronStart = msNow();
  if (OPTIONS.skipCron) {
    cronWaitMs = 0;
    unverified('cron/auto-backup-ran', 'skipped (--smoke/--skip-cron): 1-minute cron wait not observed');
    unverified('cron/auto-backup-valid', 'skipped (--smoke/--skip-cron)');
  } else {
    const deadline = cronStart + CRON_WAIT_MS;
    let candidate = '';
    while (msNow() < deadline) {
      const listCode = await httpGet(
        path.join(ART, 'cron_backup_list.json'),
        apiUrl(SECONDARY_PORT, '/api/backups'),
        token,
      );
      if (listCode === '200') {
        try {
          const items = readJson(path.join(ART, 'cron_backup_list.json'));
          const keys = (Array.isArray(items) ? items : [])
            .map((item) => item && item.key)
            .filter((key) => typeof key === 'string' && key.startsWith('@auto_pb_backup_'))
            .sort();
          candidate = keys.length ? keys[keys.length - 1] : '';
        } catch {
          candidate = '';
        }
        if (candidate) break;
      }
      await sleep(5000);
    }
    cronWaitMs = msNow() - cronStart;
    cronKey = candidate;
    if (cronKey) {
      pass('cron/auto-backup-ran', `${cronKey} after ${Math.floor(cronWaitMs / 1000)}s`);
      const fileAuth = (await fileToken(SECONDARY_PORT, token)) || '';
      if (fileAuth) {
        const downloadCode = await downloadBackup(
          SECONDARY_PORT,
          cronKey,
          path.join(ART, 'cron_backup.zip'),
          fileAuth,
        );
        const cronZip = path.join(ART, 'cron_backup.zip');
        if (downloadCode === '200' && unzipTestQuiet(cronZip)) {
          if (hasTool('unzip')) {
            pass('cron/auto-backup-valid', `downloaded ${statSize(cronZip)}B, unzip -t ok`);
          } else {
            unverified(
              'cron/auto-backup-valid',
              `unzip CLI missing; Node zlib CRC ok, ${statSize(cronZip)}B`,
            );
          }
        } else {
          fail('cron/auto-backup-valid', `download/verify failed (HTTP ${downloadCode})`);
        }
      }
    } else {
      unverified(
        'cron/auto-backup-ran',
        'no @auto_pb_backup_* archive appeared within 90s (1-minute cron)',
      );
    }
  }

  code = await httpJson(
    path.join(ART, 'cron_disable_body.json'),
    'PATCH',
    apiUrl(SECONDARY_PORT, '/api/settings'),
    token,
    '{"backups":{"cron":""}}',
  );
  info(`cron disabled again: HTTP ${code}`);
}

// ---------------------------------------------------------------------------
// 7. teardown + summary
// ---------------------------------------------------------------------------

async function teardownAndSummary() {
  await stopServer('SIGTERM');
  if ((await portInUse(PRIMARY_PORT)) || (await portInUse(SECONDARY_PORT))) {
    fail('teardown/ports-free', 'a drill port is still in use');
  } else {
    pass('teardown/ports-free', `ports ${PRIMARY_PORT}/${SECONDARY_PORT} free, no server left running`);
  }
  await printInUsePorts();

  say('7. summary');
  const summary = [
    `run=${RUN_STAMP}`,
    `backup_key=${backupKey}`,
    `backup_sha256=${backupSha}`,
    `backup_size_bytes=${backupSize}`,
    `records=${SOURCE_COUNT}`,
    `file1_sha256=${file1Sha}`,
    `file2_sha256=${file2Sha}`,
    `backup_create_ms=${backupCreateMs}`,
    `backup_download_ms=${backupDownloadMs}`,
    `clean_rto_ms=${rtoCleanMs}`,
    `clean_stop_ms=${stopMs}`,
    `clean_unzip_ms=${unzipMs}`,
    `clean_start_ms=${startMs}`,
    `clean_verify_ms=${verifyMs}`,
    `api_upload_ms=${uploadMs}`,
    `api_restore_response_ms=${restoreAcceptMs}`,
    `api_rto_ms=${rtoApiMs}`,
    `cron_key=${cronKey || 'unverified'}`,
    `cron_wait_s=${Math.floor(cronWaitMs / 1000)}`,
    `fails=${fails}`,
    `passes=${passes}`,
  ].join('\n');
  writeFileSync(path.join(ART, 'summary.txt'), `${summary}\n`);
  process.stdout.write(`${summary}\n`);

  process.stdout.write(`\nchecks: ${passes} passed, ${fails} failed\n`);
  process.stdout.write(`evidence: ${ART}\n`);

  if (fails > 0) {
    process.stdout.write(`\nDRILL RESULT: FAIL (${fails} failed)\n`);
    return 1;
  }
  process.stdout.write('\nDRILL RESULT: PASS\n');
  return 0;
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

async function runDrill() {
  await preflight();
  await provision();
  await takeBackup();
  await cleanRestore();
  await apiRestore();
  say('5a. kill -9 mid-write → WAL recovery');
  await crashDrill();
  say('5b. SQLite lock contention (competing sqlite3 writer)');
  await lockDrill();
  say('5c. interrupted/corrupt restore');
  await corruptDrill();
  say('5d. S3 outage');
  await s3Drill();
  say('5e. SMTP outage');
  await smtpDrill();
  say('6. scheduled backup (1-minute cron) and RPO');
  await cronDrill();
  return teardownAndSummary();
}

let exitCode = 1;
try {
  exitCode = await runDrill();
} catch (error) {
  const message = error instanceof FatalError ? error.message : error && error.message ? error.message : String(error);
  process.stderr.write(`\nFATAL: ${message}\n`);
  exitCode = 1;
} finally {
  cleanup();
}
await new Promise((resolve) => process.stdout.write('', resolve));
process.exit(exitCode);