#!/usr/bin/env node
/**
 * Ferrobase idle-backup RSS probe.
 *
 * Creates N manual backups against a running server and samples the server's
 * RSS after each one. On a database whose size is stable, the first backup
 * (and, with concurrent readers, the first backup on a second pooled
 * connection) fills SQLite's per-connection 32 MiB page cache; later backups
 * must not keep growing the process.
 *
 * The assertion is:
 *     RSS(last) - max(RSS(snapshot 1), RSS(snapshot 2)) < 32 MiB
 * i.e. no growth after the first/second connection has warmed up.
 *
 * Usage:
 *   node tools/soak/rss-probe.mjs \
 *     --base-url http://127.0.0.1:18126 \
 *     --server-pid 12345 \
 *     --admin-email soak-admin@example.com \
 *     --admin-password soak-admin-pass-123 \
 *     --backups 20 --readers 0 --json /tmp/rss-probe.json
 *
 * Node.js 22+, built-in modules only.
 *
 * Exit codes: 0 pass, 3 assertion failed, 1 setup/API failure, 2 bad args.
 */

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

const PROGRAM = 'ferrobase-rss-probe';
const VERSION = '1.0.0';
const DEFAULT_BACKUPS = 20;
const DEFAULT_LIMIT_MB = 32;
const DEFAULT_TIMEOUT_MS = 120000;
const DEFAULT_READER_PATH = '/api/logs?perPage=1&sort=-created&skipTotal=1';

function nowIso() {
  return new Date().toISOString();
}

function sleep(seconds) {
  return new Promise((resolve) => setTimeout(resolve, seconds * 1000));
}

function fail(message, code = 1) {
  process.stderr.write(`${PROGRAM}: ${message}\n`);
  process.exit(code);
}

function usage() {
  process.stdout.write(`Usage: node tools/soak/rss-probe.mjs [options]

Creates sequential manual backups and samples the server RSS after each one.

  --base-url URL            running Ferrobase base URL (required)
  --server-pid PID          server PID (or --pid-file / --data-dir)
  --pid-file PATH           file containing the server PID
  --data-dir DIR            data dir; used for aux DB size and a sibling pid file
  --admin-email EMAIL       superuser email (required)
  --admin-password PASS     superuser password (required)
  --backups N               number of manual backups (default ${DEFAULT_BACKUPS})
  --readers N               concurrent DB readers during the probe (default 0)
  --reader-path PATH        request URI used by each reader
                            (default "${DEFAULT_READER_PATH}")
  --assert-warmup-mb N      allowed growth after warm-up in MiB (default ${DEFAULT_LIMIT_MB})
  --interval S              seconds between backups (default 0.1)
  --json PATH               write a JSON report
  --timeout MS              per-request timeout (default ${DEFAULT_TIMEOUT_MS})

Exit codes: 0 pass, 3 assertion failed, 1 setup/API failure, 2 bad args.
`);
}

function parseArgs(argv) {
  const args = {
    base_url: '',
    server_pid: null,
    pid_file: '',
    data_dir: '',
    admin_email: '',
    admin_password: '',
    backups: DEFAULT_BACKUPS,
    readers: 0,
    reader_path: DEFAULT_READER_PATH,
    assert_warmup_mb: DEFAULT_LIMIT_MB,
    interval: 0.1,
    json: '',
    timeout_ms: DEFAULT_TIMEOUT_MS,
  };
  const intKeys = new Set(['backups', 'readers', 'timeout_ms']);
  const floatKeys = new Set(['interval', 'assert_warmup_mb']);
  for (let i = 0; i < argv.length; i += 1) {
    const raw = argv[i];
    if (raw === '--help' || raw === '-h') {
      usage();
      process.exit(0);
    }
    if (!raw.startsWith('--')) fail(`unexpected argument: ${raw}`, 2);
    let key = raw.slice(2);
    let value = null;
    const eq = key.indexOf('=');
    if (eq >= 0) {
      value = key.slice(eq + 1);
      key = key.slice(0, eq);
    }
    key = key.replace(/-/g, '_');
    if (!(key in args)) fail(`unknown option: --${key}`, 2);
    if (value === null) {
      i += 1;
      if (i >= argv.length) fail(`missing value for --${key}`, 2);
      value = argv[i];
    }
    if (intKeys.has(key)) {
      if (!/^\d+$/.test(value)) fail(`--${key} expects an integer`, 2);
      args[key] = Number(value);
    } else if (floatKeys.has(key)) {
      if (!/^\d+(\.\d+)?$/.test(value)) fail(`--${key} expects a number`, 2);
      args[key] = Number(value);
    } else if (key === 'server_pid') {
      if (!/^\d+$/.test(value)) fail('--server-pid expects an integer', 2);
      args[key] = Number(value);
    } else {
      args[key] = value;
    }
  }
  return args;
}

function rss_kb(pid) {
  try {
    const out = execFileSync('ps', ['-o', 'rss=', '-p', String(pid)], {
      encoding: 'utf8',
      timeout: 5000,
    }).trim();
    return /^\d+$/.test(out) ? Number(out) : null;
  } catch {
    return null;
  }
}

async function requestJson(method, url, token, body, timeoutMs) {
  const headers = { Accept: 'application/json' };
  if (token) headers.Authorization = token;
  if (body !== undefined && body !== null) headers['Content-Type'] = 'application/json';
  const res = await fetch(url, {
    method,
    headers,
    body: body === undefined || body === null ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let parsed = null;
  if (text) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = null;
    }
  }
  return { status: res.status, text, json: parsed };
}

async function login(baseUrl, email, password, timeoutMs) {
  const res = await requestJson(
    'POST',
    `${baseUrl}/api/collections/_superusers/auth-with-password`,
    null,
    { identity: email, password },
    timeoutMs,
  );
  if (res.status !== 200 || !res.json || !res.json.token) {
    throw new Error(`superuser login failed (HTTP ${res.status}): ${res.text.slice(0, 300)}`);
  }
  return res.json.token;
}

async function createBackup(baseUrl, token, timeoutMs) {
  const res = await requestJson('POST', `${baseUrl}/api/backups`, token, null, timeoutMs);
  if (res.status !== 200 && res.status !== 204) {
    throw new Error(`POST /api/backups failed (HTTP ${res.status}): ${res.text.slice(0, 300)}`);
  }
}

function resolvePid(args) {
  if (args.server_pid) return args.server_pid;
  const candidates = [];
  if (args.pid_file) candidates.push(args.pid_file);
  if (args.data_dir) {
    candidates.push(path.join(args.data_dir, 'server.pid'));
    candidates.push(path.join(args.data_dir, '..', 'server.pid'));
  }
  for (const candidate of candidates) {
    try {
      const raw = fs.readFileSync(candidate, 'utf8').trim();
      if (/^\d+$/.test(raw)) return Number(raw);
    } catch {
      // try the next candidate
    }
  }
  return null;
}

function auxDbBytes(dataDir) {
  if (!dataDir) return null;
  try {
    return fs.statSync(path.join(dataDir, 'auxiliary.db')).size;
  } catch {
    return null;
  }
}

function fmtInt(value) {
  return value === null || value === undefined ? 'n/a' : String(value);
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (!args.base_url) fail('--base-url is required', 2);
  if (!args.admin_email || !args.admin_password) {
    fail('--admin-email and --admin-password are required', 2);
  }
  if (args.backups < 2) fail('--backups must be at least 2', 2);
  if (args.readers < 0) fail('--readers must be >= 0', 2);
  const baseUrl = args.base_url.replace(/\/+$/, '');
  const pid = resolvePid(args);
  if (!pid) fail('server PID not found: pass --server-pid, --pid-file or --data-dir', 2);

  process.stdout.write(`${PROGRAM} ${VERSION}\n`);
  process.stdout.write(`base_url=${baseUrl} pid=${pid} `
    + `aux_db_bytes=${fmtInt(auxDbBytes(args.data_dir))} `
    + `backups=${args.backups} readers=${args.readers}\n`);

  let token;
  try {
    token = await login(baseUrl, args.admin_email, args.admin_password, args.timeout_ms);
  } catch (exc) {
    fail(exc.message, 1);
  }

  const stop = { value: false };
  const readerErrors = { count: 0 };
  const readers = [];
  const readerUrl = /^https?:/i.test(args.reader_path)
    ? args.reader_path : `${baseUrl}${args.reader_path}`;
  for (let i = 0; i < args.readers; i += 1) {
    readers.push((async () => {
      while (!stop.value) {
        try {
          await requestJson(
            'GET',
            readerUrl,
            token,
            null,
            args.timeout_ms,
          );
        } catch {
          readerErrors.count += 1;
        }
        await sleep(0.02);
      }
    })());
  }
  if (readers.length) await sleep(0.5);

  const baseline = rss_kb(pid);
  if (baseline === null) fail(`cannot read RSS for pid ${pid}`, 1);
  process.stdout.write(`baseline rss=${baseline} KiB\n`);

  const samples = [];
  try {
    for (let i = 1; i <= args.backups; i += 1) {
      const before = rss_kb(pid);
      const started = Date.now();
      await createBackup(baseUrl, token, args.timeout_ms);
      const elapsedMs = Date.now() - started;
      const after = rss_kb(pid);
      if (after === null) throw new Error(`cannot read RSS for pid ${pid}`);
      const sample = {
        index: i,
        rss_kb: after,
        delta_kb: before === null ? null : after - before,
        elapsed_ms: elapsedMs,
        utc: nowIso(),
      };
      samples.push(sample);
      process.stdout.write(`snapshot ${String(i).padStart(2)}: `
        + `rss=${String(after).padStart(6)} KiB `
        + `delta=${before === null ? 'n/a' : `${after - before >= 0 ? '+' : ''}${after - before}`} KiB `
        + `backup=${elapsedMs} ms\n`);
      if (args.interval > 0) await sleep(args.interval);
    }
  } catch (exc) {
    stop.value = true;
    await Promise.allSettled(readers);
    fail(exc.message, 1);
  }
  stop.value = true;
  await Promise.allSettled(readers);

  const first = samples[0].rss_kb;
  const second = samples.length > 1 ? samples[1].rss_kb : first;
  // After the first *and* second pooled connection have run a snapshot.
  const warmupBaseline = Math.max(first, second);
  const last = samples[samples.length - 1].rss_kb;
  const growthKb = last - warmupBaseline;
  const growthMiB = growthKb / 1024;
  const limitKb = args.assert_warmup_mb * 1024;
  const pass = growthKb < limitKb;

  process.stdout.write('\n');
  process.stdout.write(`warm-up baseline = max(snapshot 1=${first}, `
    + `snapshot 2=${second}) = ${warmupBaseline} KiB\n`);
  process.stdout.write(`last = ${last} KiB\n`);
  process.stdout.write(`growth after warm-up = ${growthKb >= 0 ? '+' : ''}${growthKb} KiB `
    + `(${growthMiB.toFixed(2)} MiB)\n`);
  process.stdout.write(`assert < ${limitKb} KiB (${args.assert_warmup_mb} MiB): `
    + `${pass ? 'PASS' : 'FAIL'}\n`);
  if (readerErrors.count) process.stdout.write(`reader errors=${readerErrors.count}\n`);

  const report = {
    schema: 1,
    harness: { name: PROGRAM, version: VERSION, node: process.version },
    probe: {
      base_url: baseUrl,
      server_pid: pid,
      data_dir: args.data_dir || null,
      auxiliary_db_bytes: auxDbBytes(args.data_dir),
      backups: args.backups,
      readers: args.readers,
      reader_path: args.readers > 0 ? args.reader_path : null,
      assert_warmup_mb: args.assert_warmup_mb,
      started_utc: samples.length ? samples[0].utc : nowIso(),
      ended_utc: samples.length ? samples[samples.length - 1].utc : nowIso(),
    },
    samples,
    result: {
      first_snapshot_kb: first,
      second_snapshot_kb: second,
      warmup_baseline_kb: warmupBaseline,
      last_snapshot_kb: last,
      growth_after_warmup_kb: growthKb,
      growth_after_warmup_mib: Number(growthMiB.toFixed(3)),
      limit_kb: limitKb,
      pass,
    },
  };
  if (args.json) {
    fs.mkdirSync(path.dirname(path.resolve(args.json)), { recursive: true });
    fs.writeFileSync(args.json, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
    process.stdout.write(`report: ${path.resolve(args.json)}\n`);
  }
  process.exit(pass ? 0 : 3);
}

main().catch((exc) => {
  process.stderr.write(`${PROGRAM}: ${exc && exc.stack ? exc.stack : exc}\n`);
  process.exit(1);
});