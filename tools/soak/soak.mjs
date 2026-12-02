#!/usr/bin/env node
/**
 * Ferrobase soak harness (Node.js 22 ESM, built-in modules only).
 *
 * Exercises a running Ferrobase server with concurrent record CRUD, filtered
 * list/get, file upload/download (sha256 verified), auth login/refresh,
 * realtime SSE subscriptions and scheduled backups, for an arbitrary duration.
 * Metrics are appended to JSONL every sample interval and a JSON + Markdown
 * report is written at the end.
 *
 * Design notes
 * ------------
 * * No third-party packages: node:http/https, crypto, fs, zlib, child_process.
 * * The harness provisions its own schema and user through the HTTP API as a
 *   superuser (the superuser itself must exist; run-72h.mjs creates it).
 * * Workload counters are cumulative and can be resumed: `--resume` reads
 *   `<jsonl>.state.json`, keeps the same run id, increments the session number
 *   and only runs the remaining part of `--duration` (total wall clock across
 *   sessions, excluding downtime).
 * * Concurrency is cooperative: every worker/SSE client is an async loop on
 *   the same event loop, so the sleep-based workers interleave without
 *   locks. Short blocking probes (`ps`, `lsof`, `sqlite3`) use spawnSync.
 * * Realtime delivery is measured per connected window. Each successful
 *   create/update/delete gets a unique title marker; the harness counts the
 *   matching SSE events. Events older than a grace period that never arrive are
 *   counted as missed. A reconnect starts a new window.
 * * Latency percentiles come from a fixed logarithmic histogram, so memory
 *   does not grow with duration.
 * * Transient network errors (timeouts, resets) are retried a bounded number of
 *   times and counted in `transient_retries` / `transient_failures`; they are
 *   never hidden.
 * * The deterministic PRNG below is not bit-compatible with Python's Mersenne
 *   Twister, but the same `--seed` still yields a reproducible run (payload
 *   bytes, `n` values and worker jitter).
 */

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import http from 'node:http';
import https from 'node:https';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';

const HARNESS_NAME = 'ferrobase-soak';
const HARNESS_VERSION = '1.0.0';
const SCHEMA_VERSION = 1;

const ITEMS_COLLECTION = 'soak_items';
const LOCKED_COLLECTION = 'soak_locked';
const USERS_COLLECTION = 'users';

// Latency histogram upper bounds in seconds. The last bucket is ">= last".
const LAT_BUCKETS_S = [
  0.0005, 0.001, 0.0015, 0.002, 0.003, 0.004, 0.005, 0.0075, 0.01,
  0.015, 0.02, 0.03, 0.04, 0.05, 0.075, 0.1, 0.15, 0.2, 0.3, 0.4,
  0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0, 7.5, 10.0, 15.0, 30.0, 60.0,
  120.0,
];

// Acceptance thresholds (identical for smoke and the 72h run).
const MAX_ERROR_RATE_EXCL_NEGATIVE = 0.001; // < 0.1 %
const MIN_REALTIME_DELIVERY = 0.999;        // >= 99.9 %
const MAX_FD_GROWTH = 8;                    // absolute descriptor slack
const MAX_5XX = 0;

// RSS leak gate (see docs/audit/soak.md "P0.4 RSS acceptance gate").
// A first large backup fills PocketBase's per-connection 32 MiB SQLite page
// cache, so a strict percentage over a small baseline is not a leak signal.
// The gate instead looks for a *sustained* rise late in the run:
//   fail only when the last workload sample is > 5 % above the sample at 80 %
//   of the run AND RSS rose on >= 5 consecutive samples in that tail window.
const RSS_WARM_MIN_S = 600.0;          // warm no earlier than 10 min
const RSS_WARM_BACKUPS = 6;            // and after six scheduled backup ticks
const RSS_WARM_CAP_FRACTION = 0.8;     // short runs warm at 80 % of duration
const RSS_TAIL_GROWTH_MAX = 0.05;      // 5 % from the 80 %-of-run sample
const RSS_TAIL_MIN_TICKS = 5;          // consecutive increases
const RSS_RECENT_MAX = 120;            // recent samples kept for diagnostics

const REALTIME_GRACE_S = 3.0;       // events younger than this are "in flight"
const REALTIME_PENDING_MAX_S = 300.0; // hard cap for unmatched pending markers
const REALTIME_EARLY_MAX_S = 60.0;  // unmatched early events are dropped after this

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

function mono() {
  return Number(process.hrtime.bigint()) / 1e9;
}

function sleep(seconds) {
  const ms = Math.max(0, seconds) * 1000;
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function pad2(value) {
  return String(value).padStart(2, '0');
}

function hhmmss() {
  const now = new Date();
  return `${pad2(now.getHours())}:${pad2(now.getMinutes())}:${pad2(now.getSeconds())}`;
}

function utc_now_iso(ts) {
  const at = ts === undefined || ts === null ? Date.now() / 1000 : ts;
  return new Date(at * 1000).toISOString().replace(/(\.\d{3})Z$/, '$1Z');
}

function utc_stamp() {
  const iso = new Date().toISOString(); // 2026-12-01T07:46:12.345Z
  const [datePart, timePart] = iso.split('T');
  return `${datePart.replace(/-/g, '')}T${timePart.slice(0, 8).replace(/:/g, '')}Z`;
}

function host_of(url) {
  try {
    const parsed = new URL(url);
    const defaultPort = parsed.protocol === 'https:' ? 443 : 80;
    const host = (parsed.hostname || '127.0.0.1').replace(/^\[|\]$/g, '');
    return { host, port: parsed.port ? Number(parsed.port) : defaultPort };
  } catch {
    return { host: '127.0.0.1', port: 80 };
  }
}

function json_bytes(obj) {
  return Buffer.from(JSON.stringify(obj), 'utf8');
}

function round_to(value, digits) {
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

function py_str(value) {
  if (value === null || value === undefined) return 'None';
  if (typeof value === 'boolean') return value ? 'True' : 'False';
  return String(value);
}

function py_repr(value) {
  if (value === null || value === undefined) return 'None';
  if (typeof value === 'boolean') return value ? 'True' : 'False';
  if (typeof value === 'string') return `'${value}'`;
  return String(value);
}

function group_int(value) {
  const text = String(value);
  const match = /^(-?)(\d+)$/.exec(text);
  if (!match) return text;
  return match[1] + match[2].replace(/\B(?=(\d{3})+(?!\d))/g, ',');
}

function fmt_int(value) {
  if (value === null || value === undefined) return 'n/a';
  return group_int(value);
}

function fmt_bytes(value) {
  if (value === null || value === undefined) return 'n/a';
  let size = Number(value);
  for (const unit of ['B', 'KiB', 'MiB', 'GiB', 'TiB']) {
    if (Math.abs(size) < 1024 || unit === 'TiB') {
      return `${size.toFixed(2)} ${unit}`;
    }
    size /= 1024.0;
  }
  return 'n/a';
}

function err_name(err) {
  return err && err.name ? err.name : 'Error';
}

function err_message(err) {
  return err && err.message !== undefined ? String(err.message) : String(err);
}

function percentile_from_hist(hist, q) {
  const total = hist.reduce((acc, value) => acc + value, 0);
  if (!total) return null;
  const target = q * total;
  let cumulative = 0;
  for (let idx = 0; idx < hist.length; idx += 1) {
    cumulative += hist[idx];
    if (cumulative >= target) return LAT_BUCKETS_S[idx] * 1000.0;
  }
  return LAT_BUCKETS_S[LAT_BUCKETS_S.length - 1] * 1000.0;
}

function quantile_dict(hist) {
  return {
    p50: percentile_from_hist(hist, 0.5),
    p95: percentile_from_hist(hist, 0.95),
    p99: percentile_from_hist(hist, 0.99),
    resolution_ms: LAT_BUCKETS_S.map((bound) => round_to(bound * 1000.0, 4)),
  };
}

function bucket_index(seconds) {
  for (let idx = 0; idx < LAT_BUCKETS_S.length; idx += 1) {
    if (seconds <= LAT_BUCKETS_S[idx]) return idx;
  }
  return LAT_BUCKETS_S.length - 1;
}

function dir_size_bytes(dirPath) {
  if (!dirPath || !fs.existsSync(dirPath)) return null;
  let stat;
  try {
    stat = fs.statSync(dirPath);
  } catch {
    return null;
  }
  if (!stat.isDirectory()) return null;
  let total = 0;
  const walk = (current) => {
    let entries;
    try {
      entries = fs.readdirSync(current, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        walk(full);
      } else {
        try {
          total += fs.statSync(full).size;
        } catch {
          // ignore unreadable entries, like the Python original
        }
      }
    }
  };
  walk(dirPath);
  return total;
}

function disk_free_bytes(dirPath) {
  let probe = dirPath;
  while (probe && !fs.existsSync(probe)) {
    const parent = path.dirname(probe);
    if (parent === probe) break;
    probe = parent;
  }
  try {
    const stat = fs.statfsSync(probe || '.');
    return stat.bavail * stat.bsize;
  } catch {
    return null;
  }
}

function which(command) {
  if (!command) return null;
  if (command.includes('/')) {
    try {
      fs.accessSync(command, fs.constants.X_OK);
      return command;
    } catch {
      return null;
    }
  }
  const searchPath = process.env.PATH || '';
  for (const dir of searchPath.split(path.delimiter)) {
    if (!dir) continue;
    const candidate = path.join(dir, command);
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch {
      // try the next PATH entry
    }
  }
  return null;
}

function run_command(command, argv, timeoutSeconds) {
  const result = spawnSync(command, argv, {
    encoding: 'utf8',
    timeout: timeoutSeconds * 1000,
    maxBuffer: 16 * 1024 * 1024,
  });
  if (result.error) throw result.error;
  return {
    status: result.status === null ? 1 : result.status,
    stdout: result.stdout || '',
    stderr: result.stderr || '',
  };
}

// Python-style percent encoding (urllib.parse.quote / urlencode).
const ALWAYS_SAFE = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.-~';

function pct_encode(text, safe = '') {
  const safeChars = new Set(ALWAYS_SAFE + safe);
  let out = '';
  for (const byte of Buffer.from(String(text), 'utf8')) {
    const ch = String.fromCharCode(byte);
    if (safeChars.has(ch)) {
      out += ch;
    } else {
      out += `%${byte.toString(16).toUpperCase().padStart(2, '0')}`;
    }
  }
  return out;
}

function urlencode(params) {
  return Object.entries(params)
    .map(([key, value]) => {
      const encoded = pct_encode(String(value), '').split('%20').join('+');
      return `${pct_encode(key, '')}=${encoded}`;
    })
    .join('&');
}

// ---------------------------------------------------------------------------
// deterministic PRNG (seed-compatible with --seed, not bit-compatible with
// Python's Mersenne Twister)
// ---------------------------------------------------------------------------

class Rng {
  constructor(seed) {
    this.state = Number(seed) >>> 0;
  }

  next_u32() {
    this.state = (this.state + 0x6d2b79f5) >>> 0;
    let t = this.state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return (t ^ (t >>> 14)) >>> 0;
  }

  random() {
    return this.next_u32() / 4294967296;
  }

  randrange(stop) {
    return Math.floor(this.random() * stop);
  }

  randint(start, stop) {
    return start + this.randrange(stop - start + 1);
  }

  uniform(start, stop) {
    return start + (stop - start) * this.random();
  }

  bytes(size) {
    const buffer = Buffer.alloc(size);
    for (let offset = 0; offset < size; offset += 4) {
      const word = this.next_u32();
      for (let shift = 0; shift < 4 && offset + shift < size; shift += 1) {
        buffer[offset + shift] = (word >>> (8 * shift)) & 0xff;
      }
    }
    return buffer;
  }
}

// ---------------------------------------------------------------------------
// zip archive reader (stored/deflate, CRC32 validated) — replaces Python's
// zipfile module without third-party packages
// ---------------------------------------------------------------------------

const CRC_TABLE = (() => {
  const table = new Int32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c;
  }
  return table;
})();

function crc32(buffer) {
  let crc = 0xffffffff;
  for (const byte of buffer) {
    crc = CRC_TABLE[(crc ^ byte) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function zip_entries(buffer) {
  const minimum = Math.max(0, buffer.length - 22 - 0xffff);
  let eocd = -1;
  for (let offset = buffer.length - 22; offset >= minimum; offset -= 1) {
    if (buffer.readUInt32LE(offset) === 0x06054b50) {
      eocd = offset;
      break;
    }
  }
  if (eocd < 0) throw new Error('not a zip archive (no end of central directory record)');
  const count = buffer.readUInt16LE(eocd + 10);
  let offset = buffer.readUInt32LE(eocd + 16);
  const entries = [];
  for (let index = 0; index < count; index += 1) {
    if (buffer.readUInt32LE(offset) !== 0x02014b50) {
      throw new Error('corrupt central directory entry');
    }
    const method = buffer.readUInt16LE(offset + 10);
    const crc = buffer.readUInt32LE(offset + 16);
    const compressedSize = buffer.readUInt32LE(offset + 20);
    const uncompressedSize = buffer.readUInt32LE(offset + 24);
    const nameLength = buffer.readUInt16LE(offset + 28);
    const extraLength = buffer.readUInt16LE(offset + 30);
    const commentLength = buffer.readUInt16LE(offset + 32);
    const localOffset = buffer.readUInt32LE(offset + 42);
    const name = buffer.toString('utf8', offset + 46, offset + 46 + nameLength);
    offset += 46 + nameLength + extraLength + commentLength;
    entries.push({
      name,
      method,
      crc,
      compressed_size: compressedSize,
      uncompressed_size: uncompressedSize,
      local_offset: localOffset,
    });
  }
  return entries;
}

function zip_entry_data(buffer, entry) {
  const local = entry.local_offset;
  if (buffer.readUInt32LE(local) !== 0x04034b50) {
    throw new Error(`corrupt local header for ${entry.name}`);
  }
  const nameLength = buffer.readUInt16LE(local + 26);
  const extraLength = buffer.readUInt16LE(local + 28);
  const start = local + 30 + nameLength + extraLength;
  const raw = buffer.subarray(start, start + entry.compressed_size);
  if (entry.method === 0) return Buffer.from(raw);
  if (entry.method === 8) return zlib.inflateRawSync(raw);
  throw new Error(`unsupported compression method ${entry.method} for ${entry.name}`);
}

// ---------------------------------------------------------------------------
// HTTP client
// ---------------------------------------------------------------------------

class HttpResult {
  constructor(status, body, headers, elapsed, error = null, label = '') {
    this.status = status;
    this.body = body;
    this.headers = headers;
    this.elapsed = elapsed;
    this.error = error;
    this.label = label;
  }

  get ok() {
    return this.status >= 200 && this.status < 400;
  }

  json() {
    if (!this.body || this.body.length === 0) return null;
    try {
      return JSON.parse(this.body.toString('utf8'));
    } catch {
      return null;
    }
  }

  text() {
    try {
      return this.body.toString('utf8');
    } catch {
      return '';
    }
  }
}

function do_http(method, url, body, headers, timeoutSeconds) {
  return new Promise((resolve) => {
    const started = mono();
    let parsed;
    try {
      parsed = new URL(url);
    } catch (err) {
      resolve(new HttpResult(0, Buffer.alloc(0), {}, 0, err_message(err)));
      return;
    }
    const isTls = parsed.protocol === 'https:';
    const transport = isTls ? https : http;
    const hostname = parsed.hostname.replace(/^\[|\]$/g, '');
    let settled = false;
    let timer = null;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      result.elapsed = mono() - started;
      resolve(result);
    };
    let req;
    try {
      req = transport.request(
        {
          protocol: parsed.protocol,
          hostname,
          port: parsed.port || (isTls ? 443 : 80),
          path: `${parsed.pathname}${parsed.search}`,
          method,
          headers,
          agent: false,
        },
        (res) => {
          const chunks = [];
          res.on('data', (chunk) => chunks.push(chunk));
          res.on('end', () => {
            finish(new HttpResult(res.statusCode === undefined ? 0 : res.statusCode,
              Buffer.concat(chunks), res.headers, 0, null));
          });
          res.on('error', (err) => {
            finish(new HttpResult(0, Buffer.alloc(0), {}, 0, err_message(err)));
          });
        },
      );
    } catch (err) {
      resolve(new HttpResult(0, Buffer.alloc(0), {}, 0, err_message(err)));
      return;
    }
    timer = setTimeout(() => {
      req.destroy(new Error(`request timed out after ${timeoutSeconds}s`));
    }, Math.max(timeoutSeconds, 0.001) * 1000);
    req.on('error', (err) => {
      finish(new HttpResult(0, Buffer.alloc(0), {}, 0, err_message(err)));
    });
    if (body !== null && body !== undefined) req.end(body);
    else req.end();
  });
}

class Api {
  /** HTTP API client with superuser/user token handling. */

  constructor(ctx) {
    this.ctx = ctx;
    this.base_url = ctx.args.base_url.replace(/\/+$/, '');
    this.timeout = ctx.args.timeout;
    this._admin_token = null;
    this._admin_login_mono = 0.0;
    this._admin_chain = Promise.resolve();
    this._user_token = null;
  }

  // -- token management ---------------------------------------------------

  async _login_admin() {
    const body = json_bytes({
      identity: this.ctx.args.admin_email,
      password: this.ctx.args.admin_password,
    });
    const headers = { Accept: 'application/json', 'Content-Type': 'application/json' };
    const result = await do_http(
      'POST', `${this.base_url}/api/collections/_superusers/auth-with-password`,
      body, headers, this.timeout,
    );
    this.ctx.stats.record_request(result.status, result.elapsed, false, 'auth_admin');
    if (result.status === 200) {
      const obj = result.json();
      const token = obj ? obj.token : null;
      if (token) {
        this._admin_token = token;
        this._admin_login_mono = mono();
        return token;
      }
    }
    this._admin_token = null;
    return null;
  }

  admin_token(force = false) {
    // Serialise concurrent logins like the Python RLock did.
    const run = async () => {
      const fresh = this._admin_token !== null
        && mono() - this._admin_login_mono < 1500;
      if (fresh && !force) return this._admin_token;
      return this._login_admin();
    };
    const result = this._admin_chain.then(run, run);
    this._admin_chain = result.then(() => undefined, () => undefined);
    return result;
  }

  set_user_token(token) {
    this._user_token = token;
  }

  user_token() {
    return this._user_token;
  }

  async login_user() {
    const body = json_bytes({
      identity: this.ctx.args.user_email,
      password: this.ctx.args.user_password,
    });
    const result = await do_http(
      'POST', `${this.base_url}/api/collections/${USERS_COLLECTION}/auth-with-password`,
      body, { Accept: 'application/json', 'Content-Type': 'application/json' },
      this.timeout,
    );
    this.ctx.stats.record_request(result.status, result.elapsed, false, 'auth_login');
    if (result.status !== 200) return false;
    const obj = result.json();
    const token = obj ? obj.token : null;
    if (!token) return false;
    this.set_user_token(token);
    return true;
  }

  async refresh_user() {
    const token = this.user_token();
    if (!token) return false;
    const result = await do_http(
      'POST', `${this.base_url}/api/collections/${USERS_COLLECTION}/auth-refresh`,
      Buffer.alloc(0), { Accept: 'application/json', Authorization: token },
      this.timeout,
    );
    this.ctx.stats.record_request(result.status, result.elapsed, false, 'auth_refresh');
    if (result.status !== 200) return false;
    const obj = result.json();
    const newToken = obj ? obj.token : null;
    if (newToken) {
      this.set_user_token(newToken);
      return true;
    }
    return false;
  }

  // -- public request -----------------------------------------------------

  /**
   * Perform one logical request with bounded transient retries.
   * Records exactly one result in the metrics (the final attempt).
   */
  async request(method, requestPath, options = {}) {
    const {
      json_data = null,
      data = null,
      content_type = null,
      auth = 'none',
      negative = false,
      label = '',
      timeout = null,
      retries = null,
      allow_reauth = true,
    } = options;

    const requestTimeout = timeout || this.timeout;
    let body = data;
    let hasBody = data !== null && data !== undefined;
    const headers = { Accept: 'application/json' };
    if (json_data !== null && json_data !== undefined) {
      body = json_bytes(json_data);
      hasBody = true;
      headers['Content-Type'] = 'application/json';
    } else if (content_type) {
      headers['Content-Type'] = content_type;
    }
    if (hasBody) {
      headers['Content-Length'] = String(body.length);
    } else if (['POST', 'PUT', 'PATCH'].includes(method)) {
      headers['Content-Length'] = '0';
    }

    const maxRetries = retries === null ? this.ctx.args.retries : retries;
    const url = this.base_url + requestPath;
    let attempt = 0;
    let reauthed = false;
    let result = null;

    for (;;) {
      if (this.ctx.workload_started_mono) await this.ctx.rate.acquire();
      const requestHeaders = { ...headers };
      if (auth === 'admin') {
        const token = await this.admin_token();
        if (token) requestHeaders.Authorization = token;
      } else if (auth === 'user') {
        const token = this.user_token();
        if (token) requestHeaders.Authorization = token;
      }

      result = await do_http(method, url, body, requestHeaders, requestTimeout);

      if (result.status === 0 && attempt < maxRetries) {
        attempt += 1;
        this.ctx.stats.note_retry();
        await sleep(Math.min(0.05 * 2 ** (attempt - 1), 0.5));
        continue;
      }

      if ([401, 403].includes(result.status) && auth === 'admin'
          && allow_reauth && !reauthed) {
        reauthed = true;
        this.ctx.stats.note_reauth();
        await this.admin_token(true);
        continue;
      }
      break;
    }

    this.ctx.stats.record_request(result.status, result.elapsed, negative,
      label || method);
    if (result.status === 0) {
      this.ctx.stats.note_transport_failure(result.error || '');
    }
    result.label = label;
    return result;
  }
}

// ---------------------------------------------------------------------------
// runtime statistics
// ---------------------------------------------------------------------------

class RealtimeClient {
  constructor(ctx, index) {
    this.ctx = ctx;
    this.index = index;
    this.live = false;
    this.pending = new Map(); // key -> monotonic timestamp
    this.early = new Map();
    this.delivered = 0;
    this.expired = 0;
    this.expected = 0;
    this.unmatched = 0;
    this.reconnects = 0;
    this.connected_windows = 0;
    this.last_event_mono = 0.0;
    this.last_error = '';
  }

  snapshot(grace = null) {
    const now = mono();
    const actualGrace = grace === null ? REALTIME_GRACE_S : grace;
    let oldPending = 0;
    for (const ts of this.pending.values()) {
      if (now - ts > actualGrace) oldPending += 1;
    }
    const denom = this.delivered + this.expired + oldPending;
    const ratio = denom ? this.delivered / denom : null;
    return {
      index: this.index,
      live: this.live,
      delivered: this.delivered,
      expected: this.expected,
      expired_missed: this.expired,
      pending_in_flight: this.pending.size,
      pending_past_grace: oldPending,
      delivery_ratio: ratio,
      unmatched: this.unmatched,
      reconnects: this.reconnects,
      connected_windows: this.connected_windows,
      last_error: this.last_error,
    };
  }
}

function marker_key(action, marker) {
  return `${action}\u0000${marker}`;
}

class Stats {
  constructor(ctx) {
    this.ctx = ctx;
    this.requests = 0;
    this.ok = 0;
    this.errors = 0;
    this.status_counts = {};
    this.neg_requests = 0;
    this.neg_errors = 0;
    this.neg_status_counts = {};
    this.neg_ok = 0;
    this.op_counts = {};
    this.hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_requests = 0;
    this.window_started = mono();
    this.bytes_uploaded = 0;
    this.bytes_downloaded = 0;
    this.file_uploads = 0;
    this.file_downloads = 0;
    this.file_sha_ok = 0;
    this.file_sha_mismatch = 0;
    this.created = 0;
    this.updated = 0;
    this.deleted = 0;
    this.mutations = 0;
    this.mutation_actions = {};
    this.initial_records = 0;
    this.retries = 0;
    this.reauths = 0;
    this.transport_failures = 0;
    this.last_transport_error = '';
    this.server_5xx = 0;
    this.thread_errors = [];
    this.auth_ok = 0;
    this.auth_fail = 0;
    this.rt_clients = [];
    // server probe
    this.rss_start_kb = null;
    this.rss_warm_kb = null;
    this.rss_end_kb = null;
    this.rss_peak_kb = null;
    this.rss_teardown_kb = null;
    this.rss_at_80pct_kb = null;
    this.rss_at_80pct_elapsed_s = null;
    this.rss_tail_prev_kb = null;
    this.rss_tail_rise_streak = 0;
    this.rss_tail_max_rise_streak = 0;
    this.rss_recent = [];
    this.backup_ticks_seen = 0;
    this.backup_key_baseline = null;
    this.fd_start = null;
    this.fd_warm = null;
    this.fd_end = null;
    this.fd_peak = null;
    this.rss_samples = 0;
    this.server_pid = null;
    this.fd_method = '';
    this.backup_count = 0;
    this.backup_auto_count = 0;
    this.backup_manual_count = 0;
    this.disk_free_start = null;
    this.disk_free_end = null;
    this.data_dir_bytes = null;
    this.workload_started_mono = mono();
    this.setup_summary = {};
    this._pending_rt_state = null;
  }

  /** Move provisioning traffic aside so workload metrics start clean. */
  begin_workload() {
    this.setup_summary = {
      requests: this.requests,
      ok: this.ok,
      errors: this.errors,
      status_counts: { ...this.status_counts },
      negative_requests: this.neg_requests,
      latency_ms: quantile_dict(this.hist),
    };
    this.requests = 0;
    this.ok = 0;
    this.errors = 0;
    this.status_counts = {};
    this.neg_requests = 0;
    this.neg_errors = 0;
    this.neg_status_counts = {};
    this.op_counts = {};
    this.hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_requests = 0;
    this.bytes_uploaded = 0;
    this.bytes_downloaded = 0;
    this.file_uploads = 0;
    this.file_downloads = 0;
    this.file_sha_ok = 0;
    this.file_sha_mismatch = 0;
    this.created = 0;
    this.updated = 0;
    this.deleted = 0;
    this.mutations = 0;
    this.mutation_actions = {};
    this.retries = 0;
    this.reauths = 0;
    this.transport_failures = 0;
    this.last_transport_error = '';
    this.server_5xx = 0;
    this.thread_errors = [];
    this.auth_ok = 0;
    this.auth_fail = 0;
    this.window_started = mono();
  }

  /** Reset only the per-sample window (used when resuming). */
  begin_window() {
    this.setup_summary = { resumed: true };
    this.window_hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_requests = 0;
    this.window_started = mono();
  }

  // -- recording ----------------------------------------------------------

  record_request(status, elapsed, negative, label) {
    this.requests += 1;
    this.window_requests += 1;
    const key = String(status);
    if (negative) {
      this.neg_requests += 1;
      this.neg_status_counts[key] = (this.neg_status_counts[key] || 0) + 1;
      if (status === 0 || status >= 400) this.neg_errors += 1;
      else this.neg_ok += 1;
    } else {
      this.status_counts[key] = (this.status_counts[key] || 0) + 1;
      if (status >= 500) this.server_5xx += 1;
      if (status === 0 || status >= 400) this.errors += 1;
      else this.ok += 1;
    }
    this.op_counts[label] = (this.op_counts[label] || 0) + 1;
    if (status !== 0 && elapsed >= 0) {
      const idx = bucket_index(elapsed);
      this.hist[idx] += 1;
      this.window_hist[idx] += 1;
    }
  }

  note_retry() {
    this.retries += 1;
  }

  note_reauth() {
    this.reauths += 1;
  }

  note_transport_failure(error) {
    this.transport_failures += 1;
    this.last_transport_error = String(error).slice(0, 300);
  }

  note_thread_error(name, exc) {
    this.thread_errors.push(`${name}: ${err_name(exc)}: ${err_message(exc)}`);
  }

  note_file_upload(size) {
    this.bytes_uploaded += size;
    this.file_uploads += 1;
  }

  note_file_download(size, shaOk) {
    this.bytes_downloaded += size;
    this.file_downloads += 1;
    if (shaOk) this.file_sha_ok += 1;
    else this.file_sha_mismatch += 1;
  }

  note_auth(ok) {
    if (ok) this.auth_ok += 1;
    else this.auth_fail += 1;
  }

  note_record_op(op) {
    if (op === 'create') this.created += 1;
    else if (op === 'update') this.updated += 1;
    else if (op === 'delete') this.deleted += 1;
  }

  // -- realtime -----------------------------------------------------------

  confirm_mutation(action, marker) {
    this.mutations += 1;
    this.mutation_actions[action] = (this.mutation_actions[action] || 0) + 1;
    const key = marker_key(action, marker);
    const now = mono();
    for (const client of this.rt_clients) {
      if (!client.live) continue;
      client.expected += 1;
      if (client.early.has(key)) {
        client.early.delete(key);
        client.delivered += 1;
        client.last_event_mono = now;
      } else {
        client.pending.set(key, now);
      }
    }
  }

  on_realtime_event(client, action, marker) {
    const key = marker_key(action, marker);
    const now = mono();
    if (client.pending.has(key)) {
      client.pending.delete(key);
      client.delivered += 1;
      client.last_event_mono = now;
    } else if (client.early.has(key)) {
      return; // duplicate event; already buffered
    } else {
      client.early.set(key, now);
    }
    if (client.early.size > 5000) {
      const cutoff = now - REALTIME_EARLY_MAX_S;
      for (const [oldKey, ts] of Array.from(client.early.entries())) {
        if (ts < cutoff) {
          client.early.delete(oldKey);
          client.unmatched += 1;
        }
      }
    }
  }

  expire_realtime(grace = REALTIME_GRACE_S) { // eslint-disable-line no-unused-vars
    const now = mono();
    for (const client of this.rt_clients) {
      for (const [key, ts] of Array.from(client.pending.entries())) {
        if (now - ts > REALTIME_PENDING_MAX_S) {
          client.pending.delete(key);
          client.expired += 1;
        }
      }
      for (const [key, ts] of Array.from(client.early.entries())) {
        if (now - ts > REALTIME_EARLY_MAX_S) {
          client.early.delete(key);
          client.unmatched += 1;
        }
      }
    }
  }

  /** Count everything still pending at shutdown as missed. */
  finalize_realtime() {
    for (const client of this.rt_clients) {
      client.expired += client.pending.size;
      client.pending.clear();
      client.early.clear();
    }
  }

  realtime_snapshot(grace = null) {
    const actualGrace = grace === null ? REALTIME_GRACE_S : grace;
    const clients = this.rt_clients.map((client) => client.snapshot(actualGrace));
    const delivered = clients.reduce((acc, c) => acc + c.delivered, 0);
    const expired = clients.reduce((acc, c) => acc + c.expired_missed, 0);
    const oldPending = clients.reduce((acc, c) => acc + c.pending_past_grace, 0);
    const expected = clients.reduce((acc, c) => acc + c.expected, 0);
    const denom = delivered + expired + oldPending;
    const ratio = denom ? delivered / denom : null;
    return {
      clients,
      clients_live: clients.filter((c) => c.live).length,
      expected,
      delivered,
      expired_missed: expired,
      pending_past_grace: oldPending,
      delivery_ratio: ratio,
      reconnects: clients.reduce((acc, c) => acc + c.reconnects, 0),
      unmatched: clients.reduce((acc, c) => acc + c.unmatched, 0),
      grace_s: actualGrace,
    };
  }

  // -- server probe -------------------------------------------------------

  record_server(rssKb, fdCount, phase) {
    this.rss_samples += 1;
    if (rssKb !== null && rssKb !== undefined) {
      if (this.rss_start_kb === null) this.rss_start_kb = rssKb;
      if (phase === 'warm' && this.rss_warm_kb === null) this.rss_warm_kb = rssKb;
      this.rss_peak_kb = this.rss_peak_kb === null
        ? rssKb : Math.max(this.rss_peak_kb, rssKb);
      if (phase === 'end') {
        // Post-workload teardown probe: reported, but not the leak end-point.
        this.rss_teardown_kb = rssKb;
      } else if (phase !== 'start') {
        // `rss_end_kb` is the last workload sample, not the teardown sample.
        this.rss_end_kb = rssKb;
        const duration = Number(this.ctx.args.duration) || 0;
        const elapsed = this.ctx.base_spent + (mono() - this.workload_started_mono);
        if (
          this.rss_at_80pct_kb === null
          && duration > 0
          && elapsed >= duration * RSS_WARM_CAP_FRACTION
        ) {
          this.rss_at_80pct_kb = rssKb;
          this.rss_at_80pct_elapsed_s = elapsed;
        }
        if (this.rss_at_80pct_kb !== null) {
          if (this.rss_tail_prev_kb !== null && rssKb > this.rss_tail_prev_kb) {
            this.rss_tail_rise_streak += 1;
          } else if (this.rss_tail_prev_kb !== null) {
            this.rss_tail_rise_streak = 0;
          }
          this.rss_tail_prev_kb = rssKb;
          this.rss_tail_max_rise_streak = Math.max(
            this.rss_tail_max_rise_streak, this.rss_tail_rise_streak,
          );
        }
        this.rss_recent.push({ elapsed_s: round_to(elapsed, 3), rss_kb: rssKb });
        if (this.rss_recent.length > RSS_RECENT_MAX) this.rss_recent.shift();
      }
    }
    if (fdCount !== null && fdCount !== undefined) {
      if (this.fd_start === null) this.fd_start = fdCount;
      if (phase === 'warm' && this.fd_warm === null) this.fd_warm = fdCount;
      this.fd_end = fdCount;
      this.fd_peak = this.fd_peak === null
        ? fdCount : Math.max(this.fd_peak, fdCount);
    }
  }

  /**
   * Count backup ticks by unique archive key, not by archive count: with
   * `cronMaxKeep` the list is capped, so `count` never grows past the cap.
   * The first poll is a baseline (archives from before the workload do not
   * count as ticks).
   */
  note_backup_keys(keys) {
    const list = keys.map(String);
    if (this.backup_key_baseline === null) {
      this.backup_key_baseline = list;
      return;
    }
    const baseline = new Set(this.backup_key_baseline);
    for (const key of list) {
      if (!baseline.has(key)) this.backup_ticks_seen += 1;
    }
    this.backup_key_baseline = list;
  }

  note_backups(total, auto, manual) {
    this.backup_count = total;
    this.backup_auto_count = auto;
    this.backup_manual_count = manual;
  }

  // -- snapshots ----------------------------------------------------------

  window_snapshot() {
    const now = mono();
    const dt = Math.max(now - this.window_started, 1e-9);
    const count = this.window_requests;
    const rps = count / dt;
    const lat = quantile_dict(this.window_hist);
    const latCum = quantile_dict(this.hist);
    this.window_requests = 0;
    this.window_hist = new Array(LAT_BUCKETS_S.length).fill(0);
    this.window_started = now;
    return {
      window_s: round_to(dt, 3),
      rps: round_to(rps, 3),
      window_requests: count,
      latency_ms_window: lat,
      latency_ms: latCum,
    };
  }

  snapshot() {
    const totalErrors = this.errors;
    const totalRequests = this.requests - this.neg_requests;
    const rate = totalRequests ? totalErrors / totalRequests : 0.0;
    const lat = quantile_dict(this.hist);
    const samples = this.hist.reduce((acc, value) => acc + value, 0);
    let avg = null;
    if (this.workload_started_mono && samples) {
      const elapsed = Math.max(mono() - this.workload_started_mono, 1e-9);
      avg = this.requests / elapsed;
    }
    return {
      requests: this.requests,
      ok: this.ok,
      errors: this.errors,
      error_rate: rate,
      negative_requests: this.neg_requests,
      negative_errors: this.neg_errors,
      negative_status_counts: { ...this.neg_status_counts },
      status_counts: { ...this.status_counts },
      server_5xx: this.server_5xx,
      op_counts: { ...this.op_counts },
      throughput_rps_avg: avg,
      latency_ms: lat,
      latency_samples: samples,
      realtime: this.realtime_snapshot(),
      bytes_uploaded: this.bytes_uploaded,
      bytes_downloaded: this.bytes_downloaded,
      file_uploads: this.file_uploads,
      file_downloads: this.file_downloads,
      file_sha256_ok: this.file_sha_ok,
      file_sha256_mismatch: this.file_sha_mismatch,
      auth_ok: this.auth_ok,
      auth_fail: this.auth_fail,
      records: {
        initial: this.initial_records,
        created: this.created,
        updated: this.updated,
        deleted: this.deleted,
        expected_final: this.initial_records + this.created - this.deleted,
        mutations: this.mutations,
        mutation_actions: { ...this.mutation_actions },
      },
      transient_retries: this.retries,
      transport_failures: this.transport_failures,
      last_transport_error: this.last_transport_error,
      thread_errors: [...this.thread_errors],
      memory_fd: {
        pid: this.server_pid,
        fd_method: this.fd_method,
        rss_start_kb: this.rss_start_kb,
        rss_warm_kb: this.rss_warm_kb,
        rss_end_kb: this.rss_end_kb,
        rss_peak_kb: this.rss_peak_kb,
        rss_teardown_kb: this.rss_teardown_kb,
        rss_at_80pct_kb: this.rss_at_80pct_kb,
        rss_at_80pct_elapsed_s: this.rss_at_80pct_elapsed_s,
        rss_tail_rise_streak: this.rss_tail_rise_streak,
        rss_tail_max_rise_streak: this.rss_tail_max_rise_streak,
        backup_ticks_seen: this.backup_ticks_seen,
        fd_start: this.fd_start,
        fd_warm: this.fd_warm,
        fd_end: this.fd_end,
        fd_peak: this.fd_peak,
        rss_samples: this.rss_samples,
      },
      backups: {
        count: this.backup_count,
        auto: this.backup_auto_count,
        manual: this.backup_manual_count,
      },
      disk: {
        free_start: this.disk_free_start,
        free_end: this.disk_free_end,
        data_dir_bytes: this.data_dir_bytes,
      },
    };
  }

  // -- resume state -------------------------------------------------------

  to_state() {
    return {
      requests: this.requests,
      ok: this.ok,
      errors: this.errors,
      status_counts: { ...this.status_counts },
      neg_requests: this.neg_requests,
      neg_errors: this.neg_errors,
      neg_status_counts: { ...this.neg_status_counts },
      op_counts: { ...this.op_counts },
      hist: [...this.hist],
      bytes_uploaded: this.bytes_uploaded,
      bytes_downloaded: this.bytes_downloaded,
      file_uploads: this.file_uploads,
      file_downloads: this.file_downloads,
      file_sha_ok: this.file_sha_ok,
      file_sha_mismatch: this.file_sha_mismatch,
      created: this.created,
      updated: this.updated,
      deleted: this.deleted,
      mutations: this.mutations,
      mutation_actions: { ...this.mutation_actions },
      initial_records: this.initial_records,
      retries: this.retries,
      reauths: this.reauths,
      transport_failures: this.transport_failures,
      server_5xx: this.server_5xx,
      thread_errors: [...this.thread_errors],
      auth_ok: this.auth_ok,
      auth_fail: this.auth_fail,
      rss_start_kb: this.rss_start_kb,
      rss_warm_kb: this.rss_warm_kb,
      rss_end_kb: this.rss_end_kb,
      rss_peak_kb: this.rss_peak_kb,
      rss_teardown_kb: this.rss_teardown_kb,
      rss_at_80pct_kb: this.rss_at_80pct_kb,
      rss_at_80pct_elapsed_s: this.rss_at_80pct_elapsed_s,
      rss_tail_prev_kb: this.rss_tail_prev_kb,
      rss_tail_rise_streak: this.rss_tail_rise_streak,
      rss_tail_max_rise_streak: this.rss_tail_max_rise_streak,
      rss_recent: [...this.rss_recent],
      backup_ticks_seen: this.backup_ticks_seen,
      backup_key_baseline: this.backup_key_baseline,
      fd_start: this.fd_start,
      fd_warm: this.fd_warm,
      fd_end: this.fd_end,
      fd_peak: this.fd_peak,
      rss_samples: this.rss_samples,
      backup_count: this.backup_count,
      backup_auto_count: this.backup_auto_count,
      backup_manual_count: this.backup_manual_count,
      disk_free_start: this.disk_free_start,
      disk_free_end: this.disk_free_end,
      data_dir_bytes: this.data_dir_bytes,
      realtime_clients: this.rt_clients.map((client) => ({
        index: client.index,
        delivered: client.delivered,
        expired: client.expired,
        expected: client.expected,
        unmatched: client.unmatched,
        reconnects: client.reconnects,
        connected_windows: client.connected_windows,
      })),
    };
  }

  load_state(state) {
    const saved = (state && state.stats) || {};
    for (const [key, value] of Object.entries(saved)) {
      if (key === 'realtime_clients') continue;
      if (['status_counts', 'neg_status_counts', 'op_counts', 'mutation_actions'].includes(key)) {
        this[key] = { ...value };
      } else if (key === 'hist') {
        this.hist = [...value];
      } else if (key === 'thread_errors') {
        this.thread_errors = [...value];
      } else if (Object.prototype.hasOwnProperty.call(this, key)) {
        this[key] = value;
      }
    }
    const clientState = new Map();
    for (const client of saved.realtime_clients || []) {
      clientState.set(client.index, client);
    }
    this._pending_rt_state = clientState;
  }

  /** Apply persisted per-client counters after the clients exist. */
  restore_rt_clients() {
    const state = this._pending_rt_state;
    if (!state) return;
    for (const client of this.rt_clients) {
      const saved = state.get(client.index);
      if (!saved) continue;
      client.delivered = Math.trunc(saved.delivered || 0);
      client.expired = Math.trunc(saved.expired || 0);
      client.expected = Math.trunc(saved.expected || 0);
      client.unmatched = Math.trunc(saved.unmatched || 0);
      client.reconnects = Math.trunc(saved.reconnects || 0);
      client.connected_windows = Math.trunc(saved.connected_windows || 0);
    }
  }
}

// ---------------------------------------------------------------------------
// server process probe
// ---------------------------------------------------------------------------

class ServerProbe {
  constructor(ctx) {
    this.ctx = ctx;
    this.pid = ctx.args.server_pid || null;
    this.method = '';
  }

  async discover() {
    if (this.pid) return this.pid;
    const port = host_of(this.ctx.args.base_url).port;
    const lsof = which('lsof');
    if (lsof) {
      try {
        const out = run_command(lsof,
          ['-nP', '-ti', `tcp:${port}`, '-sTCP:LISTEN'], 10).stdout;
        const pids = out.split(/\s+/)
          .filter((item) => item.trim() !== '' && /^\d+$/.test(item))
          .map(Number);
        if (pids.length) {
          this.pid = pids[0];
          this.method = `lsof tcp:${port}`;
          return this.pid;
        }
      } catch {
        // lsof failed; fall through to "no pid"
      }
    }
    return null;
  }

  rss_kb() {
    if (!this.pid) return null;
    const ps = which('ps');
    if (!ps) return null;
    try {
      const out = run_command(ps, ['-o', 'rss=', '-p', String(this.pid)], 10)
        .stdout.trim();
      return /^\d+$/.test(out) ? Number(out) : null;
    } catch {
      return null;
    }
  }

  fd_count() {
    if (!this.pid) return null;
    const lsof = which('lsof');
    if (lsof) {
      try {
        const out = run_command(lsof, ['-nP', '-p', String(this.pid), '-Ff'], 15)
          .stdout;
        const count = out.split(/\r?\n/).filter((line) => line.startsWith('f')).length;
        if (count) {
          this.method = 'lsof -p';
          return count;
        }
      } catch {
        // fall through to procfs
      }
    }
    const proc = `/proc/${this.pid}/fd`;
    try {
      if (fs.statSync(proc).isDirectory()) {
        this.method = 'procfs';
        return fs.readdirSync(proc).length;
      }
    } catch {
      return null;
    }
    return null;
  }

  sample(phase = 'sample') {
    const rss = this.rss_kb();
    const fd = this.fd_count();
    this.ctx.stats.server_pid = this.pid;
    this.ctx.stats.fd_method = this.method;
    this.ctx.stats.record_server(rss, fd, phase);
    return { rss, fd };
  }
}

// ---------------------------------------------------------------------------
// realtime client
// ---------------------------------------------------------------------------

class SseStream {
  /** Minimal SSE event reader over a Node readable stream. */
  constructor(res) {
    this.res = res;
    this.buffer = '';
    this.lines = [];
    this.events = [];
    this.waiter = null;
    this.ended = false;
    this.failure = null;
    res.setEncoding('utf8');
    res.on('data', (chunk) => this._feed(chunk));
    res.on('end', () => {
      this.ended = true;
      this._wake();
    });
    res.on('error', (err) => {
      this.failure = err;
      this._wake();
    });
  }

  _wake() {
    const waiter = this.waiter;
    if (waiter) {
      this.waiter = null;
      waiter();
    }
  }

  _feed(chunk) {
    this.buffer += chunk;
    for (;;) {
      const index = this.buffer.indexOf('\n');
      if (index < 0) break;
      const line = this.buffer.slice(0, index).replace(/\r$/, '');
      this.buffer = this.buffer.slice(index + 1);
      if (line === '') {
        if (this.lines.length) {
          this.events.push(this.lines);
          this.lines = [];
        }
      } else {
        this.lines.push(line);
      }
    }
    if (this.events.length) this._wake();
  }

  /** Resolve the next event, or null on per-read timeout. */
  next(timeoutSeconds) {
    const take = () => {
      if (this.events.length) return { event: this.events.shift() };
      if (this.failure) return { failure: this.failure };
      if (this.ended) return { failure: new Error('realtime stream closed') };
      return null;
    };
    const immediate = take();
    if (immediate) {
      if (immediate.failure) return Promise.reject(immediate.failure);
      return Promise.resolve(immediate.event);
    }
    return new Promise((resolve, reject) => {
      let timer = null;
      const done = (result) => {
        clearTimeout(timer);
        if (this.waiter === check) this.waiter = null;
        if (result.timeout) resolve(null);
        else if (result.failure) reject(result.failure);
        else resolve(result.event);
      };
      const check = () => {
        const result = take();
        if (result) done(result);
      };
      this.waiter = check;
      timer = setTimeout(() => done({ timeout: true }), Math.max(0, timeoutSeconds) * 1000);
      check();
    });
  }

  close() {
    try {
      this.res.destroy();
    } catch {
      // ignore
    }
  }
}

class RealtimeClientThread {
  constructor(ctx, index) {
    this.ctx = ctx;
    this.index = index;
    this.client = new RealtimeClient(ctx, index);
    const { host, port } = host_of(ctx.args.base_url);
    this.host = host;
    this.port = port;
    this.using_tls = ctx.args.base_url.startsWith('https://');
    this.promise = null;
  }

  start() {
    this.promise = this._guard();
  }

  async join(timeout = 10.0) {
    if (!this.promise) return;
    await Promise.race([this.promise, sleep(timeout)]);
  }

  async _guard() {
    while (!this.ctx.stop.is_set()) {
      try {
        await this._session();
      } catch (exc) {
        this.client.last_error = `${err_name(exc)}: ${err_message(exc)}`;
        if (!this.ctx.stop.is_set()) {
          this.ctx.log(`realtime[${this.index}] error: ${this.client.last_error}`);
        }
      } finally {
        this._set_live(false);
      }
      if (!this.ctx.stop.is_set()) {
        this.client.reconnects += 1;
        await sleep(Math.min(0.5 * (this.client.reconnects + 1), 5.0));
      }
    }
  }

  _set_live(value) {
    this.client.live = value;
    if (value) this.client.connected_windows += 1;
  }

  _connect() {
    const transport = this.using_tls ? https : http;
    return new Promise((resolve, reject) => {
      const req = transport.request(
        {
          hostname: this.host,
          port: this.port,
          path: '/api/realtime',
          method: 'GET',
          headers: { Accept: 'text/event-stream' },
          agent: false,
        },
        (res) => {
          if (res.statusCode !== 200) {
            res.resume();
            req.destroy();
            reject(new Error(`realtime connect status ${res.statusCode}`));
            return;
          }
          resolve({ req, res });
        },
      );
      req.on('error', (err) => reject(err));
      req.end();
    });
  }

  async _subscribe(clientId) {
    const body = json_bytes({
      clientId,
      subscriptions: [ITEMS_COLLECTION],
    });
    const res = await this.ctx.api.request('POST', '/api/realtime', {
      data: body,
      content_type: 'application/json',
      auth: 'admin',
      label: 'realtime_subscribe',
    });
    if (res.status !== 200 && res.status !== 204) {
      throw new Error(`realtime subscribe status ${res.status}`);
    }
  }

  async _session() {
    const { req, res } = await this._connect();
    const sse = new SseStream(res);
    try {
      const firstEvent = await sse.next(10.0);
      let clientId = null;
      for (const line of firstEvent || []) {
        if (line.startsWith('data:')) {
          let obj = null;
          try {
            obj = JSON.parse(line.slice(5).trim());
          } catch {
            continue;
          }
          if (obj) clientId = obj.clientId;
        }
      }
      if (!clientId) throw new Error('no PB_CONNECT clientId');
      await this._subscribe(clientId);
      this._set_live(true);
      this.ctx.log(`realtime[${this.index}] connected (clientId=${clientId.slice(0, 10)}...)`);
      while (!this.ctx.stop.is_set()) {
        const event = await sse.next(1.0);
        if (!event) continue;
        let eventName = '';
        let data = null;
        for (const line of event) {
          if (line.startsWith('event:')) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith('data:')) {
            try {
              data = JSON.parse(line.slice(5).trim());
            } catch {
              data = null;
            }
          }
        }
        if (eventName === 'PB_CONNECT' || eventName === '' || data === null) {
          continue;
        }
        const action = data.action;
        if (!['create', 'update', 'delete'].includes(action)) continue;
        const record = data.record || {};
        const title = record.title || '';
        if (typeof title !== 'string' || !title.startsWith(this.ctx.run_id)) {
          continue;
        }
        this.ctx.stats.on_realtime_event(this.client, action, title);
      }
    } finally {
      this._set_live(false);
      sse.close();
      try {
        req.destroy();
      } catch {
        // ignore
      }
    }
  }
}

// ---------------------------------------------------------------------------
// rate limiting
// ---------------------------------------------------------------------------

class RateLimiter {
  constructor(rps) {
    this.interval = rps <= 0 ? 0.0 : 1.0 / rps;
    this.next_slot = 0.0;
  }

  async acquire() {
    if (this.interval <= 0) return;
    const now = mono();
    const slot = Math.max(now, this.next_slot);
    this.next_slot = slot + this.interval;
    const wait = slot - now;
    if (wait > 0) await sleep(wait);
  }
}

// ---------------------------------------------------------------------------
// context / logging
// ---------------------------------------------------------------------------

class Flag {
  constructor() {
    this.signalled = false;
    this.waiters = new Set();
  }

  is_set() {
    return this.signalled;
  }

  signal() {
    if (this.signalled) return;
    this.signalled = true;
    for (const waiter of Array.from(this.waiters)) waiter(true);
    this.waiters.clear();
  }

  /** Resolve true when signalled, false after the timeout. */
  wait(seconds) {
    if (this.signalled) return Promise.resolve(true);
    return new Promise((resolve) => {
      let timer = null;
      const done = (value) => {
        clearTimeout(timer);
        this.waiters.delete(done);
        resolve(value);
      };
      timer = setTimeout(() => done(false), Math.max(0, seconds) * 1000);
      this.waiters.add(done);
    });
  }
}

class Ctx {
  constructor(args, paths) {
    this.args = args;
    this.paths = paths;
    this.stop = new Flag();
    this.stats = new Stats(this);
    this.api = null;
    this.probe = null;
    this.run_id = '';
    this.session_no = 1;
    this.base_spent = 0.0;
    this.rate = new RateLimiter(args.target_rps);
    this.collection_id = '';
    this.users_collection_id = '';
    this.jsonl_fd = null;
    this.interrupted = false;
    this.sigint_count = 0;
    this.started_utc = '';
    this.deadline = 0.0;
    this.workload_started_mono = 0.0;
  }

  log(message, force = false) {
    if (!(force || this.args.verbose)) return;
    process.stderr.write(`[soak ${hhmmss()}] ${message}\n`);
  }

  emit(obj) {
    if (obj.type === undefined) obj.type = 'event';
    if (obj.ts === undefined) obj.ts = utc_now_iso();
    if (obj.run_id === undefined) obj.run_id = this.run_id;
    if (obj.session === undefined) obj.session = this.session_no;
    const line = JSON.stringify(obj);
    if (this.jsonl_fd === null) return;
    fs.writeSync(this.jsonl_fd, `${line}\n`);
  }

  write_state() {
    write_state(this);
  }
}

// ---------------------------------------------------------------------------
// setup
// ---------------------------------------------------------------------------

function api_error_message(res) {
  const obj = res.json();
  if (obj && typeof obj === 'object' && !Array.isArray(obj)) {
    const message = obj.message || obj;
    return typeof message === 'string' ? message : JSON.stringify(message);
  }
  return res.text().slice(0, 300);
}

async function wait_health(ctx, timeoutSeconds = 30.0) {
  const deadline = mono() + timeoutSeconds;
  while (mono() < deadline) {
    const res = await ctx.api.request('GET', '/api/health', { label: 'health' });
    if (res.status === 200) return;
    await sleep(0.5);
  }
  throw new Error(`server not healthy at ${ctx.args.base_url}`);
}

async function login_admin_or_die(ctx) {
  const token = await ctx.api.admin_token(true);
  if (!token) {
    throw new Error(
      'superuser login failed. Create the superuser first, e.g.\n'
      + `  ferrobase superuser upsert ${ctx.args.admin_email} '<password>' `
      + '--dir <data-dir>\n'
      + 'or pass --admin-email/--admin-password.',
    );
  }
}

async function get_collection(ctx, name) {
  const res = await ctx.api.request('GET', `/api/collections/${name}`, {
    auth: 'admin',
    label: 'collection_get',
  });
  if (res.status === 200) return res.json();
  if (res.status === 404) return null;
  throw new Error(`GET collection ${name}: ${res.status} ${api_error_message(res)}`);
}

async function create_collection(ctx, spec) {
  const res = await ctx.api.request('POST', '/api/collections', {
    json_data: spec,
    auth: 'admin',
    label: 'collection_create',
  });
  if (res.status !== 200 && res.status !== 201) {
    throw new Error(`create collection ${spec.name}: ${res.status} ${api_error_message(res)}`);
  }
  return res.json();
}

async function ensure_items_collection(ctx) {
  const name = ITEMS_COLLECTION;
  let coll = await get_collection(ctx, name);
  if (coll === null) {
    const spec = {
      name,
      type: 'base',
      fields: [
        { name: 'title', type: 'text', required: true, max: 220 },
        { name: 'n', type: 'number' },
        { name: 'note', type: 'text', max: 4000 },
        { name: 'file', type: 'file', maxSelect: 1, maxSize: 2 * 1024 * 1024 },
      ],
      listRule: '', viewRule: '',
      createRule: '', updateRule: '', deleteRule: '',
    };
    coll = await create_collection(ctx, spec);
    // PocketBase validates relation targets by id, so a self relation is
    // added in a second PATCH after the collection id exists.
    const relation = {
      name: 'parent', type: 'relation', collectionId: coll.id, maxSelect: 1,
    };
    const fields = (coll.fields || []).filter((field) => !field.system);
    const patched = await ctx.api.request('PATCH', `/api/collections/${name}`, {
      json_data: { fields: [...fields, relation] },
      auth: 'admin',
      label: 'collection_patch',
    });
    if (patched.status !== 200 && patched.status !== 201) {
      throw new Error(`add self relation: ${patched.status} ${api_error_message(patched)}`);
    }
    coll = patched.json();
  }

  let fields = {};
  for (const field of coll.fields || []) fields[field.name] = field.type;
  const expected = {
    title: 'text', n: 'number', note: 'text', file: 'file', parent: 'relation',
  };
  for (const [fieldName, fieldType] of Object.entries(expected)) {
    if (fields[fieldName] !== fieldType) {
      // Existing schema from an older run: add the missing piece.
      if (fieldName === 'parent' && !(fieldName in fields)) {
        const relation = {
          name: 'parent', type: 'relation', collectionId: coll.id, maxSelect: 1,
        };
        const current = (coll.fields || []).filter((field) => !field.system);
        const patched = await ctx.api.request('PATCH', `/api/collections/${name}`, {
          json_data: { fields: [...current, relation] },
          auth: 'admin',
          label: 'collection_patch',
        });
        if (patched.status === 200 || patched.status === 201) {
          coll = patched.json();
          fields = {};
          for (const field of coll.fields || []) fields[field.name] = field.type;
          continue;
        }
      }
      throw new Error(
        `existing collection ${name} has incompatible field `
        + `${fieldName}=${py_repr(fields[fieldName])}, expected `
        + `${py_repr(fieldType)}; use a fresh data dir`,
      );
    }
  }
  return coll;
}

async function ensure_users(ctx) {
  let coll = await get_collection(ctx, USERS_COLLECTION);
  if (coll === null) {
    coll = await create_collection(ctx, {
      name: USERS_COLLECTION,
      type: 'auth',
      fields: [],
      listRule: '', viewRule: '',
      createRule: '', updateRule: '', deleteRule: '',
    });
  }
  return coll;
}

async function ensure_locked(ctx) {
  if (await get_collection(ctx, LOCKED_COLLECTION) !== null) return;
  await create_collection(ctx, {
    name: LOCKED_COLLECTION,
    type: 'base',
    fields: [{ name: 'title', type: 'text' }],
    // null == superuser-only, so a regular user gets a deterministic 403
    listRule: null, viewRule: null, createRule: null,
    updateRule: null, deleteRule: null,
  });
}

async function ensure_user(ctx) {
  const params = urlencode({
    filter: `(email = '${ctx.args.user_email}')`,
    perPage: 1,
  });
  const existing = await ctx.api.request(
    'GET', `/api/collections/${USERS_COLLECTION}/records?${params}`,
    { auth: 'admin', label: 'user_lookup' },
  );
  let already = false;
  if (existing.status === 200) {
    const obj = existing.json() || {};
    already = Number(obj.totalItems || 0) > 0;
  }

  if (!already) {
    const body = {
      email: ctx.args.user_email,
      password: ctx.args.user_password,
      passwordConfirm: ctx.args.user_password,
      name: 'Soak User',
      verified: true,
    };
    const res = await ctx.api.request(
      'POST', `/api/collections/${USERS_COLLECTION}/records`,
      { json_data: body, auth: 'admin', label: 'user_create' },
    );
    if (res.status !== 200 && res.status !== 201) {
      // A concurrent/previous run may have created the user between the
      // lookup and the create; the login below is the real check.
      ctx.log(`user create returned ${res.status}: ${api_error_message(res)}`);
    }
  }
  if (!(await ctx.api.login_user())) {
    throw new Error('test user login failed after provisioning');
  }
}

async function configure_backups(ctx) {
  const backups = {
    cron: ctx.args.backup_cron,
    cronMaxKeep: ctx.args.backup_max_keep,
  };
  const payload = { backups };
  if (ctx.args.logs_max_days !== null) {
    payload.logs = { maxDays: ctx.args.logs_max_days };
  }
  const res = await ctx.api.request('PATCH', '/api/settings', {
    json_data: payload,
    auth: 'admin',
    label: 'settings_patch',
  });
  if (res.status !== 200) {
    throw new Error(`PATCH settings: ${res.status} ${api_error_message(res)}`);
  }
  const obj = res.json() || {};
  const effective = obj.backups || {};
  if (effective.cron !== ctx.args.backup_cron) {
    throw new Error(`backup cron not applied: ${JSON.stringify(effective)}`);
  }
  if (ctx.args.logs_max_days !== null) {
    const logs = obj.logs || {};
    if (logs.maxDays !== ctx.args.logs_max_days) {
      throw new Error(`logs.maxDays not applied: ${JSON.stringify(logs)}`);
    }
  }
  return effective;
}

async function fetch_record_total(ctx) {
  const params = urlencode({ page: 1, perPage: 1 });
  const res = await ctx.api.request(
    'GET', `/api/collections/${ITEMS_COLLECTION}/records?${params}`,
    { auth: 'admin', label: 'records_total' },
  );
  if (res.status !== 200) {
    throw new Error(`record total: ${res.status}`);
  }
  return Number((res.json() || {}).totalItems || 0);
}

async function setup(ctx) {
  await wait_health(ctx);
  await login_admin_or_die(ctx);
  const items = await ensure_items_collection(ctx);
  await ensure_users(ctx);
  await ensure_locked(ctx);
  await ensure_user(ctx);
  await configure_backups(ctx);
  ctx.collection_id = items.id;
  ctx.users_collection_id = ((await get_collection(ctx, USERS_COLLECTION)) || {}).id || '';
  const initial = await fetch_record_total(ctx);
  if (ctx.base_spent <= 0) {
    ctx.stats.initial_records = initial;
  }
  ctx.log(
    `setup complete: collection=${ctx.collection_id} `
    + `initial_records=${ctx.stats.initial_records} (api_now=${initial})`,
    true,
  );
}

// ---------------------------------------------------------------------------
// workload
// ---------------------------------------------------------------------------

function _marker(ctx, worker, seq, suffix = '') {
  return `${ctx.run_id}-s${ctx.session_no}-w${worker}-${seq}${suffix}`;
}

async function do_file_cycle(ctx, worker, seq) {
  const rng = new Rng(ctx.args.seed + worker * 7919 + seq);
  const size = Math.max(1, Math.trunc(ctx.args.upload_mb * 1024 * 1024));
  const payload = rng.bytes(size);
  const digest = createHash('sha256').update(payload).digest('hex');
  const marker = _marker(ctx, worker, seq, '-f');
  const filename = `soak-${ctx.run_id}-${worker}-${seq}.bin`;
  const boundary = `----fbsoak${ctx.run_id}${worker}${seq}`;
  const parts = [];
  for (const [key, value] of [['title', marker], ['n', String(seq)], ['note', 'file-upload']]) {
    parts.push(Buffer.from(
      `--${boundary}\r\n`
      + `Content-Disposition: form-data; name="${key}"\r\n\r\n`
      + `${value}\r\n`,
    ));
  }
  parts.push(Buffer.concat([
    Buffer.from(
      `--${boundary}\r\n`
      + 'Content-Disposition: form-data; name="file"; '
      + `filename="${filename}"\r\n`
      + 'Content-Type: application/octet-stream\r\n\r\n',
    ),
    payload,
    Buffer.from('\r\n'),
  ]));
  parts.push(Buffer.from(`--${boundary}--\r\n`));
  const body = Buffer.concat(parts);
  const res = await ctx.api.request(
    'POST', `/api/collections/${ITEMS_COLLECTION}/records`,
    {
      data: body,
      content_type: `multipart/form-data; boundary=${boundary}`,
      auth: 'admin',
      label: 'file_upload',
    },
  );
  if (res.status !== 200 && res.status !== 201) return;
  const rec = res.json() || {};
  const rid = rec.id;
  const stored = rec.file;
  if (!rid || !stored) return;
  ctx.stats.note_record_op('create');
  ctx.stats.note_file_upload(payload.length);
  ctx.stats.confirm_mutation('create', marker);
  const url = `/api/files/${ctx.collection_id}/${rid}/${pct_encode(String(stored))}`;
  const dl = await ctx.api.request('GET', url, { auth: 'admin', label: 'file_download' });
  if (dl.status === 200) {
    const got = createHash('sha256').update(dl.body).digest('hex');
    ctx.stats.note_file_download(dl.body.length, got === digest);
  }
  // delete the file record again so the data dir stays bounded
  const dres = await ctx.api.request(
    'DELETE', `/api/collections/${ITEMS_COLLECTION}/records/${rid}`,
    { auth: 'admin', label: 'file_delete' },
  );
  if (dres.status === 200 || dres.status === 204) {
    ctx.stats.note_record_op('delete');
    ctx.stats.confirm_mutation('delete', marker);
  }
}

async function do_auth_cycle(ctx) {
  if (await ctx.api.login_user()) ctx.stats.note_auth(true);
  else ctx.stats.note_auth(false);
  if (await ctx.api.refresh_user()) ctx.stats.note_auth(true);
  else ctx.stats.note_auth(false);
}

async function do_negative_probe(ctx, worker, seq) { // eslint-disable-line no-unused-vars
  const which = Math.trunc(seq / 25) % 5;
  if (which === 0) {
    const params = urlencode({ filter: '((((' });
    await ctx.api.request(
      'GET', `/api/collections/${ITEMS_COLLECTION}/records?${params}`,
      { auth: 'admin', negative: true, label: 'negative_bad_filter' },
    );
  } else if (which === 1) {
    await ctx.api.request(
      'GET',
      `/api/collections/${ITEMS_COLLECTION}/records/doesnotexist123456`,
      { auth: 'admin', negative: true, label: 'negative_missing_record' },
    );
  } else if (which === 2) {
    await ctx.api.request(
      'POST', `/api/collections/${LOCKED_COLLECTION}/records`,
      {
        json_data: { title: 'denied' },
        auth: 'user',
        negative: true,
        label: 'negative_user_403',
      },
    );
  } else if (which === 3) {
    await ctx.api.request(
      'POST', '/api/collections/_superusers/auth-with-password',
      {
        json_data: {
          identity: ctx.args.admin_email,
          password: 'definitely-not-the-password',
        },
        negative: true,
        label: 'negative_bad_credentials',
      },
    );
  } else {
    await ctx.api.request(
      'GET', '/api/collections/doesnotexistcollection',
      { auth: 'admin', negative: true, label: 'negative_missing_collection' },
    );
  }
}

async function worker_loop(ctx, worker) {
  const rng = new Rng(ctx.args.seed + worker);
  const retained = []; // [id, title] pairs, rolling set
  let seq = 0;
  ctx.log(`worker[${worker}] started`);
  while (!ctx.stop.is_set()) {
    if (mono() >= ctx.deadline) break;
    seq += 1;
    const marker = _marker(ctx, worker, seq);
    const nValue = rng.randint(0, 1000000);

    const created = await ctx.api.request(
      'POST', `/api/collections/${ITEMS_COLLECTION}/records`,
      {
        json_data: {
          title: marker,
          n: nValue,
          note: `worker=${worker} seq=${seq}`,
        },
        auth: 'admin',
        label: 'record_create',
      },
    );
    if (created.status !== 200 && created.status !== 201) {
      if (created.status === 401 || created.status === 403) {
        await ctx.api.admin_token(true);
      }
      continue;
    }
    const rec = created.json() || {};
    const rid = rec.id;
    if (!rid) continue;
    ctx.stats.note_record_op('create');
    ctx.stats.confirm_mutation('create', marker);
    let currentTitle = marker;

    // get
    await ctx.api.request(
      'GET', `/api/collections/${ITEMS_COLLECTION}/records/${rid}`,
      { auth: 'admin', label: 'record_get' },
    );

    // list with filter + sort + page
    const params = urlencode({
      filter: `(title ~ '${ctx.run_id}') && (n >= 0)`,
      sort: '-n,id',
      page: 1,
      perPage: 5,
    });
    await ctx.api.request(
      'GET', `/api/collections/${ITEMS_COLLECTION}/records?${params}`,
      { auth: 'admin', label: 'record_list' },
    );

    // update (the title carries the mutation marker for realtime)
    const updatedTitle = `${marker}-u`;
    const upd = await ctx.api.request(
      'PATCH', `/api/collections/${ITEMS_COLLECTION}/records/${rid}`,
      {
        json_data: {
          note: `updated worker=${worker} seq=${seq}`,
          title: updatedTitle,
          n: nValue + 1,
        },
        auth: 'admin',
        label: 'record_update',
      },
    );
    if (upd.status === 200 || upd.status === 204) {
      ctx.stats.note_record_op('update');
      ctx.stats.confirm_mutation('update', updatedTitle);
      currentTitle = updatedTitle;
    }

    // delete, but retain a small rolling set
    if (seq % 10 === 0) {
      if (retained.length >= ctx.args.retain_per_worker) {
        const [oldId, oldTitle] = retained.shift();
        const dres = await ctx.api.request(
          'DELETE', `/api/collections/${ITEMS_COLLECTION}/records/${oldId}`,
          { auth: 'admin', label: 'record_delete' },
        );
        if (dres.status === 200 || dres.status === 204) {
          ctx.stats.note_record_op('delete');
          ctx.stats.confirm_mutation('delete', oldTitle);
        }
      }
      retained.push([rid, currentTitle]);
    } else {
      const dres = await ctx.api.request(
        'DELETE', `/api/collections/${ITEMS_COLLECTION}/records/${rid}`,
        { auth: 'admin', label: 'record_delete' },
      );
      if (dres.status === 200 || dres.status === 204) {
        ctx.stats.note_record_op('delete');
        ctx.stats.confirm_mutation('delete', currentTitle);
      }
    }

    if (seq % 40 === 0) {
      try {
        await do_file_cycle(ctx, worker, seq);
      } catch (exc) {
        ctx.stats.note_thread_error(`worker-${worker}-file`, exc);
      }
    }

    if (seq % 60 === 0) {
      try {
        await do_auth_cycle(ctx);
      } catch (exc) {
        ctx.stats.note_thread_error(`worker-${worker}-auth`, exc);
      }
    }

    if (seq % 25 === 0) {
      try {
        await do_negative_probe(ctx, worker, seq);
      } catch (exc) {
        ctx.stats.note_thread_error(`worker-${worker}-negative`, exc);
      }
    }

    // small jitter so workers do not stay in lockstep when unthrottled
    if (ctx.rate.interval <= 0) {
      await sleep(rng.uniform(0.0, 0.005));
    }
  }
  ctx.log(`worker[${worker}] stopped after ${seq} iterations`);
}

async function worker_guard(ctx, index) {
  try {
    await worker_loop(ctx, index);
  } catch (exc) {
    ctx.stats.note_thread_error(`worker-${index}`, exc);
    ctx.log(`worker[${index}] crashed: ${err_name(exc)}: ${err_message(exc)}`, true);
  }
}

// ---------------------------------------------------------------------------
// metrics sampler
// ---------------------------------------------------------------------------

class Sampler {
  constructor(ctx) {
    this.ctx = ctx;
    this.promise = null;
    this.count = 0;
    this.peak_rps = 0.0;
  }

  start() {
    this.promise = this._guard();
  }

  async join(timeout = 15.0) {
    if (!this.promise) return;
    await Promise.race([this.promise, sleep(timeout)]);
  }

  async _guard() {
    const interval = this.ctx.args.sample_interval;
    while (!(await this.ctx.stop.wait(interval))) {
      try {
        await this.sample();
      } catch (exc) {
        this.ctx.stats.note_thread_error('sampler', exc);
      }
    }
    try {
      await this.sample(true);
    } catch (exc) {
      this.ctx.stats.note_thread_error('sampler-final', exc);
    }
  }

  async sample(final = false) {
    const ctx = this.ctx;
    this.count += 1;
    const window = ctx.stats.window_snapshot();
    this.peak_rps = Math.max(this.peak_rps, window.rps);
    if (ctx.probe) {
      const elapsed = mono() - ctx.stats.workload_started_mono;
      const totalElapsed = ctx.base_spent + elapsed;
      const duration = Number(ctx.args.duration) || 0;
      const warmCapS = duration > 0
        ? duration * RSS_WARM_CAP_FRACTION : RSS_WARM_MIN_S;
      const warmBaseS = Math.min(RSS_WARM_MIN_S, warmCapS);
      const backupsConfigured = String(ctx.args.backup_cron || '').trim() !== '';
      const backupsReady = !backupsConfigured
        || ctx.stats.backup_ticks_seen >= RSS_WARM_BACKUPS;
      let phase = 'sample';
      // Warm after max(10 min, six backup ticks), capped at 80 % of a short
      // run. A backup runs `VACUUM INTO`, which fills SQLite's 32 MiB
      // per-connection page cache; sampling before that would count the
      // cache warm-up as a leak. Warm-up is a reporting anchor; the pass/fail
      // decision is the late-run trend gate in `compute_acceptance`.
      if (
        ctx.stats.rss_warm_kb === null
        && totalElapsed >= warmBaseS
        && (backupsReady || totalElapsed >= warmCapS)
      ) {
        phase = 'warm';
      }
      // Keep the final sampler sample as the last *workload* sample; the
      // separate post-drain `probe.sample('end')` records teardown.
      ctx.probe.sample(phase);
    }

    // backups: one cheap API call per sample
    let backups = null;
    try {
      const res = await ctx.api.request('GET', '/api/backups', {
        auth: 'admin',
        label: 'backup_list',
      });
      if (res.status === 200) {
        const arr = res.json() || [];
        const autoArr = arr.filter((b) => String(b.key || '').startsWith('@auto_'));
        const auto = autoArr.length;
        const manual = arr.length - auto;
        ctx.stats.note_backups(arr.length, auto, manual);
        ctx.stats.note_backup_keys(autoArr.map((b) => b.key));
        backups = { count: arr.length, auto, manual };
      }
    } catch {
      // a failed backup poll must not break the sampler
    }

    if (ctx.args.data_dir) {
      const free = disk_free_bytes(ctx.args.data_dir);
      if (ctx.stats.disk_free_start === null) ctx.stats.disk_free_start = free;
      ctx.stats.disk_free_end = free;
      if (this.count % 6 === 0 || final) {
        ctx.stats.data_dir_bytes = dir_size_bytes(ctx.args.data_dir);
      }
    }

    const snap = ctx.stats.snapshot();
    const elapsed = mono() - ctx.workload_started_mono;
    ctx.emit({
      type: 'metric',
      elapsed_s: round_to(elapsed, 3),
      window_s: window.window_s,
      rps: window.rps,
      window_requests: window.window_requests,
      requests: snap.requests,
      ok: snap.ok,
      errors: snap.errors,
      error_rate: snap.error_rate,
      status: snap.status_counts,
      negative_status: snap.negative_status_counts,
      latency_ms: window.latency_ms_window,
      latency_ms_cumulative: window.latency_ms,
      realtime: {
        clients: snap.realtime.clients_live,
        expected: snap.realtime.expected,
        delivered: snap.realtime.delivered,
        delivery_ratio: snap.realtime.delivery_ratio,
        reconnects: snap.realtime.reconnects,
      },
      bytes_uploaded: snap.bytes_uploaded,
      bytes_downloaded: snap.bytes_downloaded,
      records: snap.records,
      server: {
        rss_kb: snap.memory_fd.rss_end_kb,
        fd_count: snap.memory_fd.fd_end,
      },
      backups,
      disk_free_bytes: ctx.stats.disk_free_end,
      data_dir_bytes: ctx.stats.data_dir_bytes,
      transient_retries: snap.transient_retries,
      transport_failures: snap.transport_failures,
      thread_errors: snap.thread_errors.length,
    });
    ctx.write_state();
    if (this.count % 6 === 0 || final) {
      const ratio = snap.realtime.delivery_ratio;
      const ratioText = ratio !== null ? `${(ratio * 100).toFixed(3)}%` : 'n/a';
      const p95 = window.latency_ms_window.p95 || 0;
      ctx.log(
        `t=${elapsed.toFixed(1).padStart(7)}s `
        + `rps=${window.rps.toFixed(2).padStart(7)} `
        + `req=${String(snap.requests).padStart(8)} `
        + `err=${String(snap.errors).padStart(5)} `
        + `p95=${p95.toFixed(2).padStart(8)}ms `
        + `rt=${ratioText} `
        + `rss=${py_str(snap.memory_fd.rss_end_kb)}KB `
        + `fd=${py_str(snap.memory_fd.fd_end)}`,
        true,
      );
    }
  }
}

// ---------------------------------------------------------------------------
// final checks / report
// ---------------------------------------------------------------------------

function sqlite_scalar(dbPath, sql, timeoutSeconds = 120.0) {
  const sqlite = which('sqlite3');
  if (!sqlite) throw new Error('sqlite3 CLI not found');
  const proc = run_command(sqlite,
    ['-cmd', '.timeout 5000', dbPath, sql], timeoutSeconds);
  if (proc.status !== 0) {
    throw new Error(`sqlite3 failed: ${proc.stderr.trim().slice(0, 300)}`);
  }
  return proc.stdout.trim();
}

function run_integrity(ctx) {
  const result = {
    db: null,
    integrity: null,
    journal_mode: null,
    wal_present: null,
    sqlite3: Boolean(which('sqlite3')),
    record_count: null,
    error: null,
    bytes: null,
  };
  if (!ctx.args.data_dir) {
    result.error = 'no --data-dir given; skipped';
    return result;
  }
  const db = path.join(ctx.args.data_dir, 'data.db');
  result.db = db;
  if (!fs.existsSync(db)) {
    result.error = `${db} not found`;
    return result;
  }
  result.wal_present = fs.existsSync(`${db}-wal`);
  result.bytes = fs.statSync(db).size;
  if (result.sqlite3) {
    try {
      result.integrity = sqlite_scalar(db, 'PRAGMA integrity_check;');
      result.journal_mode = sqlite_scalar(db, 'PRAGMA journal_mode;');
      result.record_count = Number(sqlite_scalar(
        db, `SELECT count(*) FROM ${ITEMS_COLLECTION};`,
      ));
    } catch (exc) {
      result.error = `${err_name(exc)}: ${err_message(exc)}`;
    }
  }
  return result;
}

async function list_backups(ctx) {
  const res = await ctx.api.request('GET', '/api/backups', {
    auth: 'admin',
    label: 'backup_list_final',
    retries: 3,
  });
  if (res.status !== 200) return [];
  const data = res.json();
  return Array.isArray(data) ? data : [];
}

async function verify_backup_archive(ctx, backups) {
  /** Download the newest backup (auto if possible) and validate it. */
  const out = {
    available: backups.length,
    auto: backups.filter((b) => String(b.key || '').startsWith('@auto_')).length,
    manual: 0,
    key: null,
    downloaded_bytes: 0,
    zip_ok: false,
    entries: 0,
    has_data_db: false,
    extracted_integrity: null,
    extracted_records: null,
    error: null,
    created_manual: false,
  };
  out.manual = out.available - out.auto;
  if (!backups.length) {
    // fall back to a manual archive so the restore path is still exercised
    const res = await ctx.api.request('POST', '/api/backups', {
      auth: 'admin',
      label: 'backup_create_manual',
    });
    out.created_manual = res.status === 200 || res.status === 204;
    backups = await list_backups(ctx);
    out.available = backups.length;
    out.auto = backups.filter((b) => String(b.key || '').startsWith('@auto_')).length;
    out.manual = out.available - out.auto;
  }
  if (!backups.length) {
    out.error = 'no backup archives available';
    return out;
  }

  const auto = backups.filter((b) => String(b.key || '').startsWith('@auto_'));
  const pool = auto.length ? auto : backups;
  let target = pool[0];
  for (const candidate of pool) {
    if (String(candidate.modified || '') > String(target.modified || '')) {
      target = candidate;
    }
  }
  const key = py_str(target.key);
  out.key = key;

  const tokRes = await ctx.api.request('POST', '/api/files/token', {
    auth: 'admin',
    label: 'backup_file_token',
  });
  if (tokRes.status !== 200) {
    out.error = `file token status ${tokRes.status}`;
    return out;
  }
  const token = (tokRes.json() || {}).token;
  if (!token) {
    out.error = 'no file token';
    return out;
  }

  const quotedKey = pct_encode(key, '');
  const requestPath = `/api/backups/${quotedKey}?token=${pct_encode(token, '')}`;
  const res = await ctx.api.request('GET', requestPath, {
    label: 'backup_download',
    retries: 3,
  });
  if (res.status !== 200) {
    out.error = `download status ${res.status}: ${res.text().slice(0, 200)}`;
    return out;
  }
  out.downloaded_bytes = res.body.length;

  const tmpdir = fs.mkdtempSync(path.join(os.tmpdir(), 'fbsoak-backup-'));
  try {
    let names = [];
    let zipOk = false;
    try {
      const entries = zip_entries(res.body);
      names = entries.map((entry) => entry.name);
      out.entries = names.length;
      out.has_data_db = names.includes('data.db');
      zipOk = true;
      for (const entry of entries) {
        const data = zip_entry_data(res.body, entry);
        if (crc32(data) !== entry.crc) {
          throw new Error(`CRC mismatch for ${entry.name}`);
        }
        if (entry.name === 'data.db' && out.has_data_db) {
          fs.writeFileSync(path.join(tmpdir, 'data.db'), data);
        }
      }
    } catch (exc) {
      out.error = `zip: ${err_name(exc)}: ${err_message(exc)}`;
      return out;
    }
    out.zip_ok = zipOk;
    const extracted = path.join(tmpdir, 'data.db');
    if (fs.existsSync(extracted) && which('sqlite3')) {
      try {
        out.extracted_integrity = sqlite_scalar(extracted, 'PRAGMA integrity_check;');
        out.extracted_records = Number(sqlite_scalar(
          extracted, `SELECT count(*) FROM ${ITEMS_COLLECTION};`,
        ));
      } catch (exc) {
        out.error = `extracted db: ${err_name(exc)}: ${err_message(exc)}`;
      }
    }
  } finally {
    try {
      fs.rmSync(tmpdir, { recursive: true, force: true });
    } catch {
      // best effort cleanup
    }
  }
  return out;
}

async function build_checks(ctx) {
  const snap = ctx.stats.snapshot();
  const checks = {};
  checks.health = null;
  const res = await ctx.api.request('GET', '/api/health', { label: 'final_health' });
  checks.health = res.status === 200;

  const integrity = run_integrity(ctx);
  checks.integrity = integrity;

  let apiTotal = null;
  try {
    apiTotal = await fetch_record_total(ctx);
  } catch (exc) {
    checks.record_total_error = `${err_name(exc)}: ${err_message(exc)}`;
  }
  const expected = snap.records.expected_final;
  const sqliteTotal = integrity.record_count;
  checks.records = {
    initial: snap.records.initial,
    created: snap.records.created,
    deleted: snap.records.deleted,
    expected_final: expected,
    api_total: apiTotal,
    sqlite_total: sqliteTotal,
    api_consistent: apiTotal !== null ? apiTotal === expected : null,
    sqlite_consistent: sqliteTotal !== null ? sqliteTotal === expected : null,
  };

  let backups = await list_backups(ctx);
  // Verification may create a manual archive as a fallback, so the
  // availability table is built afterwards to keep the report consistent.
  const backupVerify = await verify_backup_archive(ctx, backups);
  backups = await list_backups(ctx);
  const auto = backups.filter((b) => String(b.key || '').startsWith('@auto_')).length;
  const manual = backups.length - auto;
  ctx.stats.note_backups(backups.length, auto, manual);
  checks.backups_list = {
    count: backups.length,
    auto,
    manual,
    retention_max_keep: ctx.args.backup_max_keep,
    retention_ok: ctx.args.backup_max_keep > 0
      ? auto <= ctx.args.backup_max_keep : true,
    keys: backups.map((b) => py_str(b.key)).slice(0, 20),
  };
  checks.backup_verify = backupVerify;

  checks.memory_fd = snap.memory_fd;
  checks.disk = snap.disk;
  checks.thread_errors = snap.thread_errors;
  return checks;
}

function compute_acceptance(ctx, snap, checks) {
  const items = [];
  const add = (name, threshold, observed, passed, note = '') => {
    items.push({
      name,
      threshold,
      observed,
      pass: Boolean(passed),
      note,
    });
  };

  const errRate = snap.error_rate;
  add('error_rate_excluding_negative', '< 0.1 %',
    `${(errRate * 100).toFixed(4)} %`,
    errRate < MAX_ERROR_RATE_EXCL_NEGATIVE,
    `${snap.errors} errors / ${snap.requests - snap.negative_requests} non-negative requests`);

  add('server_5xx', '0', snap.server_5xx,
    snap.server_5xx <= MAX_5XX,
    'transport failures are reported separately');

  const rt = snap.realtime;
  const ratio = rt.delivery_ratio;
  add('realtime_delivery', '>= 99.9 %',
    ratio !== null ? `${(ratio * 100).toFixed(4)} %` : 'n/a',
    (ratio !== null && ratio >= MIN_REALTIME_DELIVERY)
    || ctx.args.realtime_clients === 0,
    `delivered=${rt.delivered} expired_missed=${rt.expired_missed} `
    + `expected=${rt.expected} reconnects=${rt.reconnects}`);

  add('transport_failures', '0', snap.transport_failures,
    snap.transport_failures === 0,
    snap.last_transport_error || 'retries were recovered');

  const integrity = checks.integrity || {};
  add('sqlite_integrity_check', 'ok',
    integrity.integrity || integrity.error || 'not run',
    integrity.integrity === 'ok',
    `db=${py_str(integrity.db)} wal_present=${py_str(integrity.wal_present)}`);

  const records = checks.records || {};
  add('record_count_consistency', 'api == sqlite == expected',
    `api=${py_str(records.api_total)} sqlite=${py_str(records.sqlite_total)} `
    + `expected=${py_str(records.expected_final)}`,
    Boolean(records.api_consistent) && Boolean(records.sqlite_consistent),
    'expected = initial + created - deleted');

  const backupVerify = checks.backup_verify || {};
  const backupList = checks.backups_list || {};
  const backupOk = Boolean(backupVerify.zip_ok)
    && Boolean(backupVerify.has_data_db)
    && backupVerify.extracted_integrity === 'ok'
    && (backupList.count || 0) >= 1;
  add('backups_created_and_verified',
    '>=1 archive, zip ok, extracted data.db ok',
    `count=${py_str(backupList.count)} key=${py_str(backupVerify.key)} `
    + `zip_ok=${py_str(backupVerify.zip_ok)} `
    + `restored_integrity=${py_str(backupVerify.extracted_integrity)}`,
    backupOk,
    backupVerify.error || '');

  add('backup_retention', `auto <= ${ctx.args.backup_max_keep}`,
    `auto=${py_str(backupList.auto)} manual=${py_str(backupList.manual)}`,
    Boolean(backupList.retention_ok),
    'backups.cronMaxKeep');

  const mem = checks.memory_fd || {};
  const end = mem.rss_end_kb;
  const base80 = mem.rss_at_80pct_kb;
  const tailGrowth = (base80 && end) ? (end - base80) / base80 : null;
  const tailStreak = Number(mem.rss_tail_max_rise_streak) || 0;
  const tailTooHigh = tailGrowth !== null && tailGrowth > RSS_TAIL_GROWTH_MAX;
  const tailSustained = tailStreak >= RSS_TAIL_MIN_TICKS;
  const rssPass = tailGrowth !== null && !(tailTooHigh && tailSustained);
  const legacyWarm = mem.rss_warm_kb || mem.rss_start_kb;
  const legacyGrowth = (legacyWarm && end) ? (end - legacyWarm) / legacyWarm : null;
  add('rss_trend',
    `not (> ${(RSS_TAIL_GROWTH_MAX * 100).toFixed(0)} % from 80%-of-run AND `
    + `>= ${RSS_TAIL_MIN_TICKS} consecutive rises)`,
    tailGrowth !== null
      ? `${(tailGrowth * 100).toFixed(2)} % `
        + `(${py_str(end)}KB vs 80%=${py_str(base80)}KB), `
        + `max consecutive rises=${tailStreak}`
      : 'n/a',
    rssPass,
    `start=${py_str(mem.rss_start_kb)}KB warm=${py_str(mem.rss_warm_kb)}KB `
    + `end=${py_str(end)}KB teardown=${py_str(mem.rss_teardown_kb)}KB `
    + `peak=${py_str(mem.rss_peak_kb)}KB `
    + `legacy_growth=${legacyGrowth !== null ? (legacyGrowth * 100).toFixed(2) : 'n/a'}% `
    + `backup_ticks=${py_str(mem.backup_ticks_seen)}`);

  const fdWarm = mem.fd_warm || mem.fd_start;
  const fdEnd = mem.fd_end;
  const fdGrowth = (fdEnd !== null && fdEnd !== undefined
    && fdWarm !== null && fdWarm !== undefined) ? fdEnd - fdWarm : null;
  add('fd_growth', `<= +${MAX_FD_GROWTH} descriptors`,
    fdGrowth !== null ? `${fdGrowth >= 0 ? '+' : ''}${fdGrowth}` : 'n/a',
    fdGrowth !== null && fdGrowth <= MAX_FD_GROWTH,
    `warm=${py_str(fdWarm)} end=${py_str(fdEnd)} peak=${py_str(mem.fd_peak)}`);

  add('no_thread_exceptions', '0',
    (checks.thread_errors || []).length,
    !(checks.thread_errors && checks.thread_errors.length),
    (checks.thread_errors || []).join('; ').slice(0, 300));

  add('server_healthy_at_end', 'HTTP 200',
    checks.health ? '200' : 'failed',
    Boolean(checks.health));

  return items;
}

function report_paths(report_arg, jsonl_path) {
  let base;
  if (report_arg) {
    base = report_arg;
  } else if (jsonl_path.endsWith('.jsonl')) {
    base = `${jsonl_path.slice(0, -'.jsonl'.length)}.report`;
  } else {
    base = `${jsonl_path}.report`;
  }
  const ext = path.extname(base);
  const root = ext === '.json' || ext === '.md' ? base.slice(0, -ext.length) : base;
  return [`${root}.json`, `${root}.md`];
}

function build_report(ctx, checks, acceptance, ended_mono) {
  const snap = ctx.stats.snapshot();
  const elapsed = Math.max(ended_mono - ctx.workload_started_mono, 0.0);
  const overall = acceptance.every((item) => item.pass)
    && !checks.error
    && !ctx.interrupted;
  return {
    schema: SCHEMA_VERSION,
    harness: {
      name: HARNESS_NAME,
      version: HARNESS_VERSION,
      node: process.version.replace(/^v/, ''),
    },
    run: {
      run_id: ctx.run_id,
      session: ctx.session_no,
      label: ctx.args.run_label,
      started_utc: ctx.started_utc,
      ended_utc: utc_now_iso(),
      duration_requested_s: ctx.args.duration,
      duration_elapsed_s: round_to(ctx.base_spent + elapsed, 3),
      session_elapsed_s: round_to(elapsed, 3),
      interrupted: ctx.interrupted,
      resumed: ctx.base_spent > 0,
      config: {
        base_url: ctx.args.base_url,
        workers: ctx.args.workers,
        realtime_clients: ctx.args.realtime_clients,
        target_rps: ctx.args.target_rps,
        upload_mb: ctx.args.upload_mb,
        seed: ctx.args.seed,
        sample_interval_s: ctx.args.sample_interval,
        backup_cron: ctx.args.backup_cron,
        backup_max_keep: ctx.args.backup_max_keep,
        logs_max_days: ctx.args.logs_max_days,
        data_dir: ctx.args.data_dir,
        retain_per_worker: ctx.args.retain_per_worker,
        retries: ctx.args.retries,
      },
    },
    environment: {
      hostname: os.hostname(),
      platform: `${process.platform} ${os.release()} ${os.arch()}`,
      server_pid: ctx.stats.server_pid,
      fd_method: ctx.stats.fd_method,
      cwd: process.cwd(),
    },
    metrics: snap,
    setup: ctx.stats.setup_summary,
    checks,
    acceptance,
    overall_pass: overall,
  };
}

function write_markdown(filePath, report) {
  const run = report.run;
  const m = report.metrics;
  const checks = report.checks;
  const mem = checks.memory_fd || {};
  const disk = checks.disk || {};
  const integrity = checks.integrity || {};
  const records = checks.records || {};
  const backupVerify = checks.backup_verify || {};
  const backupList = checks.backups_list || {};
  const rt = m.realtime;
  const lat = m.latency_ms;

  const lines = [];
  lines.push(`# Ferrobase soak report — ${run.run_id}`);
  lines.push('');
  lines.push(`Generated ${report.run.ended_utc} by `
    + `\`${report.harness.name} ${report.harness.version}\` `
    + `(Node ${report.harness.node}).`);
  lines.push('');
  let status = report.overall_pass ? '**PASS**' : '**FAIL**';
  if (run.interrupted) status += ' (interrupted)';
  lines.push(`Overall: ${status}`);
  lines.push('');
  lines.push('## Run');
  lines.push('');
  lines.push('| Item | Value |');
  lines.push('|---|---|');
  lines.push('| Base URL | `' + run.config.base_url + '` |');
  lines.push(`| Session / resumed | ${run.session} / ${py_str(run.resumed)} |`);
  lines.push(`| Duration requested | ${run.duration_requested_s} s |`);
  lines.push(`| Duration measured (cumulative) | ${run.duration_elapsed_s} s |`);
  lines.push(`| Workers / realtime clients | ${run.config.workers} / ${run.config.realtime_clients} |`);
  lines.push(`| Target RPS | ${run.config.target_rps || 'unthrottled'} |`);
  lines.push('| Backup cron / max keep | `'
    + run.config.backup_cron + '` / ' + run.config.backup_max_keep + ' |');
  lines.push(`| Seed / upload size | ${run.config.seed} / ${run.config.upload_mb} MiB |`);
  lines.push(`| Host | \`${report.environment.hostname}\` (${report.environment.platform}) |`);
  lines.push(`| Server PID / fd probe | ${py_str(report.environment.server_pid)} / ${report.environment.fd_method || 'n/a'} |`);
  lines.push('');
  lines.push('## Throughput and latency');
  lines.push('');
  lines.push('| Metric | Value |');
  lines.push('|---|---:|');
  lines.push(`| Requests | ${fmt_int(m.requests)} |`);
  lines.push(`| OK | ${fmt_int(m.ok)} |`);
  lines.push(`| Errors | ${fmt_int(m.errors)} |`);
  lines.push(`| Error rate (all) | ${(m.error_rate * 100).toFixed(4)} % |`);
  lines.push(`| Negative probes | ${fmt_int(m.negative_requests)} |`);
  const avgRps = m.throughput_rps_avg === null || m.throughput_rps_avg === undefined
    ? 'n/a' : m.throughput_rps_avg.toFixed(2);
  lines.push(`| Average RPS | ${avgRps} |`);
  const p50 = lat.p50 === null ? 'n/a' : lat.p50.toFixed(2);
  const p95 = lat.p95 === null ? 'n/a' : lat.p95.toFixed(2);
  const p99 = lat.p99 === null ? 'n/a' : lat.p99.toFixed(2);
  lines.push(`| p50 / p95 / p99 | ${p50} / ${p95} / ${p99} ms |`);
  lines.push(`| Latency samples | ${fmt_int(m.latency_samples)} |`);
  lines.push('');
  lines.push('Status counts (workload): ' + Object.keys(m.status_counts).sort()
    .map((key) => `\`${key}\`=${m.status_counts[key]}`).join(', '));
  lines.push('');
  lines.push('Negative probe statuses: ' + Object.keys(m.negative_status_counts).sort()
    .map((key) => `\`${key}\`=${m.negative_status_counts[key]}`).join(', '));
  lines.push('');
  lines.push('## Realtime');
  lines.push('');
  lines.push('| Client | Delivered | Expected | Expired missed | Ratio | Reconnects |');
  lines.push('|---:|---:|---:|---:|---:|---:|');
  for (const client of rt.clients) {
    const ratio = client.delivery_ratio !== null
      ? `${(client.delivery_ratio * 100).toFixed(4)} %` : 'n/a';
    lines.push(`| ${client.index} | ${group_int(client.delivered)} | `
      + `${group_int(client.expected)} | ${group_int(client.expired_missed)} | `
      + `${ratio} | ${client.reconnects} |`);
  }
  const allRatio = rt.delivery_ratio !== null
    ? `${(rt.delivery_ratio * 100).toFixed(4)} %` : 'n/a';
  lines.push(`| **all** | **${group_int(rt.delivered)}** | `
    + `**${group_int(rt.expected)}** | **${group_int(rt.expired_missed)}** | `
    + `**${allRatio}** | **${rt.reconnects}** |`);
  lines.push('');
  lines.push('## Files and auth');
  lines.push('');
  lines.push('| Metric | Value |');
  lines.push('|---|---:|');
  lines.push(`| Files uploaded | ${fmt_int(m.file_uploads)} |`);
  lines.push(`| Files downloaded | ${fmt_int(m.file_downloads)} |`);
  lines.push(`| sha256 verified / mismatched | ${group_int(m.file_sha256_ok)} / ${group_int(m.file_sha256_mismatch)} |`);
  lines.push(`| Bytes uploaded / downloaded | ${fmt_bytes(m.bytes_uploaded)} / ${fmt_bytes(m.bytes_downloaded)} |`);
  lines.push(`| Auth login/refresh ok / failed | ${group_int(m.auth_ok)} / ${group_int(m.auth_fail)} |`);
  lines.push(`| Transient retries / transport failures | ${group_int(m.transient_retries)} / ${group_int(m.transport_failures)} |`);
  lines.push('');
  lines.push('## Memory, file descriptors, disk');
  lines.push('');
  lines.push('| Metric | Value |');
  lines.push('|---|---:|');
  lines.push(`| RSS start / warm / end (workload) / teardown / peak | `
    + `${fmt_int(mem.rss_start_kb)} / ${fmt_int(mem.rss_warm_kb)} / `
    + `${fmt_int(mem.rss_end_kb)} / ${fmt_int(mem.rss_teardown_kb)} / `
    + `${fmt_int(mem.rss_peak_kb)} KiB |`);
  const warmRss = mem.rss_warm_kb || mem.rss_start_kb;
  const endRss = mem.rss_end_kb;
  if (warmRss && endRss) {
    const legacy = ((endRss - warmRss) / warmRss) * 100;
    lines.push(`| RSS legacy growth (warm → workload end) | ${legacy >= 0 ? '+' : ''}${legacy.toFixed(2)} % |`);
  }
  const base80 = mem.rss_at_80pct_kb;
  if (base80 && endRss) {
    const tail = ((endRss - base80) / base80) * 100;
    lines.push(`| RSS trend (80%-of-run → workload end) | ${tail >= 0 ? '+' : ''}${tail.toFixed(2)} %; `
      + `max consecutive rises=${py_str(mem.rss_tail_max_rise_streak)} |`);
  }
  lines.push(`| FDs start / warm / end / peak | ${py_str(mem.fd_start)} / `
    + `${py_str(mem.fd_warm)} / ${py_str(mem.fd_end)} / ${py_str(mem.fd_peak)} |`);
  lines.push(`| Data dir size | ${fmt_bytes(disk.data_dir_bytes)} |`);
  lines.push(`| Disk free start / end | ${fmt_bytes(disk.free_start)} / `
    + `${fmt_bytes(disk.free_end)} |`);
  lines.push('');
  lines.push('## Records, integrity and backups');
  lines.push('');
  lines.push('| Check | Value |');
  lines.push('|---|---|');
  lines.push(`| Expected records (initial + created - deleted) | ${fmt_int(records.expected_final)} |`);
  lines.push(`| API / SQLite record count | ${fmt_int(records.api_total)} / ${fmt_int(records.sqlite_total)} |`);
  lines.push(`| api.consistent / sqlite.consistent | ${py_str(records.api_consistent)} / ${py_str(records.sqlite_consistent)} |`);
  lines.push('| `PRAGMA integrity_check` | '
    + (integrity.integrity || integrity.error || 'not run') + ' |');
  lines.push(`| WAL / SHM present | ${py_str(integrity.wal_present)} |`);
  lines.push(`| Backups available (auto / manual) | ${py_str(backupList.count)} (${py_str(backupList.auto)} / ${py_str(backupList.manual)}) |`);
  lines.push(`| Backup retention ok | ${py_str(backupList.retention_ok)} |`);
  lines.push('| Verified archive | `' + py_str(backupVerify.key) + '` |');
  lines.push(`| ZIP ok / entries / has data.db | ${py_str(backupVerify.zip_ok)} / ${py_str(backupVerify.entries)} / ${py_str(backupVerify.has_data_db)} |`);
  lines.push(`| Extracted data.db integrity / records | ${py_str(backupVerify.extracted_integrity)} / ${fmt_int(backupVerify.extracted_records)} |`);
  lines.push('');
  lines.push('## Acceptance criteria');
  lines.push('');
  lines.push('| Criterion | Threshold | Observed | Result |');
  lines.push('|---|---|---|---|');
  for (const item of report.acceptance) {
    const result = item.pass ? 'PASS' : 'FAIL';
    lines.push(`| ${item.name} | ${item.threshold} | `
      + `${item.observed} | **${result}** |`);
  }
  lines.push('');
  if (report.metrics.thread_errors.length) {
    lines.push('## Thread exceptions');
    lines.push('');
    for (const err of report.metrics.thread_errors) {
      lines.push('- `' + err + '`');
    }
    lines.push('');
  }
  lines.push('## Notes');
  lines.push('');
  lines.push('- Latency percentiles are read from a fixed logarithmic '
    + 'histogram; p50/p95 are upper bucket bounds, so the true '
    + 'value is at or below the reported figure.');
  lines.push('- Realtime delivery counts an event as delivered only when '
    + 'the matching record id/action marker was observed while the '
    + 'client was subscribed. Events still in flight after the '
    + '3 s grace period count as missed.');
  lines.push('- Error rate excludes the deliberate negative probes '
    + '(malformed filter, 404, 403, bad credentials). '
    + 'Transport failures (status 0) are counted in both the error '
    + 'rate and `transport_failures`.');
  lines.push('- `server_5xx` counts status 0 and HTTP 5xx for '
    + 'non-negative requests; negative probes are excluded.');
  lines.push('');
  fs.writeFileSync(filePath, `${lines.join('\n')}\n`, 'utf8');
}

function write_reports(ctx, checks, acceptance, ended_mono) {
  const report = build_report(ctx, checks, acceptance, ended_mono);
  const [jsonPath, mdPath] = report_paths(ctx.args.report, ctx.args.jsonl);
  for (const filePath of [jsonPath, mdPath]) {
    const parent = path.dirname(filePath);
    if (parent) fs.mkdirSync(parent, { recursive: true });
  }
  fs.writeFileSync(jsonPath, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
  write_markdown(mdPath, report);
  return { json: jsonPath, md: mdPath, report };
}

// ---------------------------------------------------------------------------
// state / resume
// ---------------------------------------------------------------------------

function state_path(jsonl_path) {
  return `${jsonl_path}.state.json`;
}

function load_state(ctx) {
  const statePath = state_path(ctx.args.jsonl);
  if (!fs.existsSync(statePath)) return false;
  let state;
  try {
    state = JSON.parse(fs.readFileSync(statePath, 'utf8'));
  } catch (exc) {
    throw new Error(`cannot read resume state ${statePath}: ${err_message(exc)}`);
  }
  ctx.run_id = state.run_id || ctx.run_id;
  ctx.session_no = Math.trunc(state.session_no || 0) + 1;
  ctx.base_spent = Number(state.spent_seconds || 0.0);
  ctx.started_utc = state.started_utc || ctx.started_utc;
  ctx.stats.load_state(state);
  ctx.stats.restore_rt_clients();
  ctx.log(`resumed ${ctx.run_id}: session=${ctx.session_no} `
    + `spent=${ctx.base_spent.toFixed(1)}s`, true);
  return true;
}

function write_state(ctx) {
  const statePath = state_path(ctx.args.jsonl);
  let elapsed = 0.0;
  if (ctx.workload_started_mono) {
    elapsed = Math.max(mono() - ctx.workload_started_mono, 0.0);
  }
  const state = {
    schema: SCHEMA_VERSION,
    run_id: ctx.run_id,
    session_no: ctx.session_no,
    started_utc: ctx.started_utc,
    spent_seconds: round_to(ctx.base_spent + elapsed, 3),
    config: {
      base_url: ctx.args.base_url,
      workers: ctx.args.workers,
      realtime_clients: ctx.args.realtime_clients,
      upload_mb: ctx.args.upload_mb,
      seed: ctx.args.seed,
      backup_cron: ctx.args.backup_cron,
      backup_max_keep: ctx.args.backup_max_keep,
      data_dir: ctx.args.data_dir,
    },
    stats: ctx.stats.to_state(),
  };
  const tmp = `${statePath}.tmp`;
  try {
    fs.writeFileSync(tmp, JSON.stringify(state), 'utf8');
    fs.renameSync(tmp, statePath);
  } catch (exc) {
    ctx.log(`WARN: cannot write state: ${err_message(exc)}`, true);
  }
}

// ---------------------------------------------------------------------------
// argument parsing / main
// ---------------------------------------------------------------------------

const CLI_PROG = 'soak.mjs';
const CLI_DESCRIPTION = 'Ferrobase resumable soak harness (stdlib only).';

const CLI_ARGS = [
  { option: '--base-url', metavar: 'BASE_URL', dest: 'base_url' },
  { option: '--duration', metavar: 'DURATION', dest: 'duration', kind: 'int', help: 'total run seconds (cumulative with --resume) (default: 600)' },
  { option: '--workers', metavar: 'WORKERS', dest: 'workers', kind: 'int' },
  { option: '--realtime-clients', metavar: 'REALTIME_CLIENTS', dest: 'realtime_clients', kind: 'int' },
  { option: '--admin-email', metavar: 'ADMIN_EMAIL', dest: 'admin_email' },
  { option: '--admin-password', metavar: 'ADMIN_PASSWORD', dest: 'admin_password' },
  { option: '--user-email', metavar: 'USER_EMAIL', dest: 'user_email' },
  { option: '--user-password', metavar: 'USER_PASSWORD', dest: 'user_password' },
  { option: '--jsonl', metavar: 'JSONL', dest: 'jsonl' },
  { option: '--report', metavar: 'REPORT', dest: 'report' },
  { option: '--seed', metavar: 'SEED', dest: 'seed', kind: 'int' },
  { option: '--upload-mb', metavar: 'UPLOAD_MB', dest: 'upload_mb', kind: 'float' },
  { option: '--verbose', dest: 'verbose', kind: 'flag' },
  { option: '--data-dir', metavar: 'DATA_DIR', dest: 'data_dir', help: 'server data dir, for integrity/disk checks (default: )' },
  { option: '--server-pid', metavar: 'SERVER_PID', dest: 'server_pid', kind: 'int', help: 'server PID (default: discover via lsof) (default: 0)' },
  { option: '--backup-cron', metavar: 'BACKUP_CRON', dest: 'backup_cron' },
  { option: '--backup-max-keep', metavar: 'BACKUP_MAX_KEEP', dest: 'backup_max_keep', kind: 'int' },
  { option: '--logs-max-days', metavar: 'LOGS_MAX_DAYS', dest: 'logs_max_days', kind: 'int', help: 'optionally PATCH settings.logs.maxDays (default: None)' },
  { option: '--target-rps', metavar: 'TARGET_RPS', dest: 'target_rps', kind: 'float', help: 'global request-per-second cap; 0 = unthrottled (default: 0.0)' },
  { option: '--sample-interval', metavar: 'SAMPLE_INTERVAL', dest: 'sample_interval', kind: 'int' },
  { option: '--retries', metavar: 'RETRIES', dest: 'retries', kind: 'int', help: 'transient network retries per request (default: 2)' },
  { option: '--timeout', metavar: 'TIMEOUT', dest: 'timeout', kind: 'float' },
  { option: '--retain-per-worker', metavar: 'RETAIN_PER_WORKER', dest: 'retain_per_worker', kind: 'int' },
  { option: '--resume', dest: 'resume', kind: 'flag' },
  { option: '--run-label', metavar: 'RUN_LABEL', dest: 'run_label' },
  { option: '--quick', dest: 'quick', kind: 'flag', hidden: true },
];

function default_args() {
  return {
    base_url: 'http://127.0.0.1:18100',
    duration: 600,
    workers: 8,
    realtime_clients: 2,
    admin_email: 'soak-admin@example.com',
    admin_password: 'soak-admin-pass-123',
    user_email: 'soak-user@example.com',
    user_password: 'soak-user-pass-123',
    jsonl: '',
    report: '',
    seed: 20261201,
    upload_mb: 0.25,
    verbose: false,
    data_dir: '',
    server_pid: 0,
    backup_cron: '*/5 * * * *',
    backup_max_keep: 2,
    logs_max_days: null,
    target_rps: 0.0,
    sample_interval: 10,
    retries: 2,
    timeout: 15.0,
    retain_per_worker: 3,
    resume: false,
    run_label: '',
    quick: false,
  };
}

function wrap_text(text, width) {
  const words = text.split(/\s+/).filter((word) => word !== '');
  const lines = [];
  let line = '';
  for (const word of words) {
    if (!line) line = word;
    else if (line.length + 1 + word.length <= width) line += ` ${word}`;
    else {
      lines.push(line);
      line = word;
    }
  }
  if (line) lines.push(line);
  return lines;
}

function usage_line() {
  const visible = CLI_ARGS.filter((arg) => !arg.hidden);
  const parts = visible.map((arg) => (arg.kind === 'flag'
    ? `[${arg.option}]`
    : `[${arg.option} ${arg.metavar}]`));
  const head = `usage: ${CLI_PROG} [-h]`;
  const lines = [];
  let line = head;
  const indent = ' '.repeat('usage: '.length + CLI_PROG.length + 1);
  for (const part of parts) {
    if (line.length + 1 + part.length <= 79) line += ` ${part}`;
    else {
      lines.push(line);
      line = indent + part;
    }
  }
  lines.push(line);
  return lines.join('\n');
}

function help_text() {
  const lines = [usage_line(), '', CLI_DESCRIPTION, '', 'options:'];
  const helpIndent = 24;
  lines.push(`${'  -h, --help'.padEnd(helpIndent)}show this help message and exit`);
  for (const arg of CLI_ARGS) {
    if (arg.hidden) continue;
    const invocation = arg.kind === 'flag' ? arg.option : `${arg.option} ${arg.metavar}`;
    const head = `  ${invocation}`;
    if (!arg.help) {
      lines.push(head);
      continue;
    }
    const wrapped = wrap_text(arg.help, 79 - helpIndent);
    if (head.length + 2 <= helpIndent) {
      lines.push(head.padEnd(helpIndent) + wrapped[0]);
    } else {
      lines.push(head);
      lines.push(' '.repeat(helpIndent) + wrapped[0]);
    }
    for (const extra of wrapped.slice(1)) {
      lines.push(' '.repeat(helpIndent) + extra);
    }
  }
  return `${lines.join('\n')}\n`;
}

function cli_error(message) {
  process.stderr.write(`${usage_line()}\n`);
  process.stderr.write(`${CLI_PROG}: error: ${message}\n`);
  process.exit(2);
}

function parse_args(argv) {
  const args = default_args();
  const byOption = new Map(CLI_ARGS.map((entry) => [entry.option, entry]));
  let index = 0;
  while (index < argv.length) {
    const token = argv[index];
    if (token === '-h' || token === '--help') {
      process.stdout.write(help_text());
      process.exit(0);
    }
    let name = token;
    let inlineValue;
    let hasInline = false;
    if (token.startsWith('--') && token.includes('=')) {
      const split = token.indexOf('=');
      name = token.slice(0, split);
      inlineValue = token.slice(split + 1);
      hasInline = true;
    }
    const entry = byOption.get(name);
    if (!entry) cli_error(`unrecognized arguments: ${token}`);
    if (entry.kind === 'flag') {
      if (hasInline) {
        cli_error(`argument ${name}: ignored explicit argument '${inlineValue}'`);
      }
      args[entry.dest] = true;
      index += 1;
      continue;
    }
    let raw;
    if (hasInline) {
      raw = inlineValue;
      index += 1;
    } else {
      if (index + 1 >= argv.length) {
        cli_error(`argument ${name}: expected one argument`);
      }
      raw = argv[index + 1];
      index += 2;
    }
    if (entry.kind === 'int') {
      if (!/^[+-]?\d+$/.test(raw.trim())) {
        cli_error(`argument ${name}: invalid int value: '${raw}'`);
      }
      args[entry.dest] = Number.parseInt(raw, 10);
    } else if (entry.kind === 'float') {
      const value = Number(raw);
      if (raw.trim() === '' || Number.isNaN(value)) {
        cli_error(`argument ${name}: invalid float value: '${raw}'`);
      }
      args[entry.dest] = value;
    } else {
      args[entry.dest] = raw;
    }
  }
  return args;
}

function signal_setup(ctx) {
  const handler = () => {
    ctx.sigint_count += 1;
    if (ctx.sigint_count >= 2) {
      process.stderr.write('\nsecond signal: exiting immediately\n');
      try {
        if (ctx.jsonl_fd !== null) fs.fsyncSync(ctx.jsonl_fd);
      } catch {
        // ignore
      }
      process.exit(130);
    }
    ctx.interrupted = true;
    ctx.log('signal received: stopping gracefully (press again twice to '
      + 'force)', true);
    ctx.stop.signal();
  };
  process.on('SIGINT', handler);
  process.on('SIGTERM', handler);
}

async function flush_stdio() {
  for (const stream of [process.stdout, process.stderr]) {
    try {
      if (stream.writableLength > 0) {
        await new Promise((resolve) => stream.once('drain', resolve));
      }
    } catch {
      // stream may already be closed
    }
  }
}

async function main(argv) {
  const args = parse_args(argv);
  const stamp = utc_stamp();
  let jsonlPath;
  if (args.jsonl) {
    jsonlPath = path.resolve(args.jsonl);
  } else {
    jsonlPath = path.join(os.tmpdir(), 'ferrobase-soak', `soak-${stamp}.jsonl`);
  }
  fs.mkdirSync(path.dirname(jsonlPath) || '.', { recursive: true });
  args.jsonl = jsonlPath;

  const ctx = new Ctx(args, { jsonl: jsonlPath });
  const runRng = new Rng(args.seed);
  ctx.run_id = `soak-${stamp}-${runRng.randrange(1 << 20).toString(16).padStart(5, '0')}`;
  ctx.started_utc = utc_now_iso();
  ctx.workload_started_mono = 0.0;
  ctx.deadline = 0.0;

  let remaining;
  if (args.resume) {
    if (!load_state(ctx)) {
      process.stderr.write(`error: --resume but no state at ${state_path(jsonlPath)}\n`);
      return 2;
    }
    remaining = args.duration - ctx.base_spent;
    if (remaining <= 0) {
      process.stderr.write(
        `error: state already accounts for ${ctx.base_spent.toFixed(1)}s `
        + `>= --duration ${args.duration}s; use a larger duration or `
        + `delete ${state_path(jsonlPath)}\n`,
      );
      return 2;
    }
  } else {
    remaining = Number(args.duration);
  }

  ctx.jsonl_fd = fs.openSync(jsonlPath, 'a');
  ctx.api = new Api(ctx);
  ctx.probe = new ServerProbe(ctx);
  await ctx.probe.discover();
  signal_setup(ctx);

  process.stdout.write(`${HARNESS_NAME} ${HARNESS_VERSION}: base_url=${args.base_url} `
    + `duration=${remaining.toFixed(0)}s workers=${args.workers} `
    + `realtime=${args.realtime_clients} `
    + `target_rps=${args.target_rps || 'unthrottled'}\n`);

  try {
    await setup(ctx);
  } catch (exc) {
    process.stderr.write(`setup failed: ${err_name(exc)}: ${err_message(exc)}\n`);
    try {
      fs.closeSync(ctx.jsonl_fd);
    } catch {
      // ignore
    }
    return 1;
  }

  if (ctx.base_spent > 0) {
    ctx.stats.begin_window();
  } else {
    ctx.stats.begin_workload();
  }

  ctx.emit({
    type: 'start',
    base_url: args.base_url,
    duration_s: remaining,
    workers: args.workers,
    realtime_clients: args.realtime_clients,
    target_rps: args.target_rps,
    seed: args.seed,
    upload_mb: args.upload_mb,
    collection_id: ctx.collection_id,
    initial_records: ctx.stats.initial_records,
    config: {
      backup_cron: args.backup_cron,
      backup_max_keep: args.backup_max_keep,
      data_dir: args.data_dir,
    },
  });

  // baseline probe before the workload starts
  ctx.probe.sample('start');
  if (args.data_dir) {
    ctx.stats.disk_free_start = disk_free_bytes(args.data_dir);
    ctx.stats.data_dir_bytes = dir_size_bytes(args.data_dir);
    ctx.stats.disk_free_end = ctx.stats.disk_free_start;
  }

  ctx.workload_started_mono = mono();
  ctx.deadline = ctx.workload_started_mono + remaining;
  ctx.stats.workload_started_mono = ctx.workload_started_mono;
  ctx.stats.window_started = ctx.workload_started_mono;

  // realtime clients first, so create/update/delete events are observed
  const rtClients = [];
  for (let idx = 0; idx < args.realtime_clients; idx += 1) {
    const client = new RealtimeClientThread(ctx, idx);
    ctx.stats.rt_clients.push(client.client);
    client.start();
    rtClients.push(client);
  }
  ctx.stats.restore_rt_clients();

  const workers = [];
  for (let idx = 0; idx < args.workers; idx += 1) {
    workers.push(worker_guard(ctx, idx));
  }

  const sampler = new Sampler(ctx);
  sampler.start();

  let nextStatus = ctx.workload_started_mono + 60.0;
  try {
    while (!ctx.stop.is_set()) {
      if (mono() >= ctx.deadline) {
        ctx.log('duration reached: stopping workload', true);
        break;
      }
      if (mono() >= nextStatus) {
        const snap = ctx.stats.snapshot();
        ctx.log(
          `progress: req=${snap.requests} err=${snap.errors} `
          + `rt=${py_str(snap.realtime.delivery_ratio)} `
          + `rss=${py_str(snap.memory_fd.rss_end_kb)}KB`,
          true,
        );
        nextStatus += 60.0;
      }
      await sleep(0.2);
    }
  } finally {
    ctx.stop.signal();
    for (const worker of workers) {
      await Promise.race([worker, sleep(30)]);
    }
    // give in-flight realtime events a moment to arrive
    await sleep(1.5);
    for (const client of rtClients) {
      await client.join(10);
    }
    await sampler.join(20);
    ctx.stats.expire_realtime(REALTIME_GRACE_S);
    ctx.stats.finalize_realtime();
    if (args.data_dir) {
      ctx.stats.disk_free_end = disk_free_bytes(args.data_dir);
      ctx.stats.data_dir_bytes = dir_size_bytes(args.data_dir);
    }
  }

  const endedMono = mono();
  // final probe after the workload has drained
  try {
    ctx.probe.sample('end');
  } catch (exc) {
    ctx.stats.note_thread_error('probe-final', exc);
  }

  let checks = {};
  let acceptance = [];
  try {
    checks = await build_checks(ctx);
    acceptance = compute_acceptance(ctx, ctx.stats.snapshot(), checks);
  } catch (exc) {
    ctx.stats.note_thread_error('final-checks', exc);
    checks = { error: `${err_name(exc)}: ${err_message(exc)}` };
    acceptance = [];
  }

  const paths = write_reports(ctx, checks, acceptance, endedMono);
  ctx.write_state();
  ctx.emit({
    type: 'final',
    interrupted: ctx.interrupted,
    elapsed_s: round_to(ctx.base_spent + endedMono - ctx.workload_started_mono, 3),
    overall_pass: paths.report.overall_pass,
    report_json: paths.json,
    report_md: paths.md,
    requests: ctx.stats.requests,
    errors: ctx.stats.errors,
  });
  try {
    fs.fsyncSync(ctx.jsonl_fd);
    fs.closeSync(ctx.jsonl_fd);
  } catch {
    // ignore
  }

  const snap = ctx.stats.snapshot();
  process.stdout.write('\n=== soak summary ===\n');
  process.stdout.write(`requests=${snap.requests} ok=${snap.ok} `
    + `errors=${snap.errors} `
    + `error_rate=${(snap.error_rate * 100).toFixed(4)}%\n`);
  const latText = [snap.latency_ms.p50, snap.latency_ms.p95, snap.latency_ms.p99]
    .map((value) => (value === null ? 'n/a' : value.toFixed(2))).join('/');
  process.stdout.write(`latency p50/p95/p99 ms = ${latText}\n`);
  const rtRatio = snap.realtime.delivery_ratio !== null
    ? `${(snap.realtime.delivery_ratio * 100).toFixed(4)}%`
    : 'n/a';
  process.stdout.write(`realtime delivered=${snap.realtime.delivered} `
    + `expected=${snap.realtime.expected} ratio=${rtRatio} `
    + `reconnects=${snap.realtime.reconnects}\n`);
  process.stdout.write(`rss start/warm/end(workload)/teardown KB = `
    + `${py_str(snap.memory_fd.rss_start_kb)}/`
    + `${py_str(snap.memory_fd.rss_warm_kb)}/`
    + `${py_str(snap.memory_fd.rss_end_kb)}/`
    + `${py_str(snap.memory_fd.rss_teardown_kb)}; `
    + `80%=${py_str(snap.memory_fd.rss_at_80pct_kb)} `
    + `tail_rises=${py_str(snap.memory_fd.rss_tail_max_rise_streak)}; `
    + `fd start/warm/end = ${py_str(snap.memory_fd.fd_start)}/`
    + `${py_str(snap.memory_fd.fd_warm)}/`
    + `${py_str(snap.memory_fd.fd_end)}\n`);
  process.stdout.write(`backups=${snap.backups.count} `
    + `(auto=${snap.backups.auto})\n`);
  process.stdout.write(`report: ${paths.json}\n`);
  process.stdout.write(`markdown: ${paths.md}\n`);
  process.stdout.write(`jsonl: ${jsonlPath}\n`);
  process.stdout.write(`overall: ${paths.report.overall_pass ? 'PASS' : 'FAIL'}\n`);
  if (snap.thread_errors.length) {
    process.stdout.write('thread errors:\n');
    for (const err of snap.thread_errors) {
      process.stdout.write(`  - ${err}\n`);
    }
  }
  return paths.report.overall_pass ? 0 : 3;
}

main(process.argv.slice(2))
  .then(async (code) => {
    await flush_stdio();
    process.exit(code);
  })
  .catch(async (err) => {
    process.stderr.write(`fatal: ${err_name(err)}: ${err_message(err)}\n`);
    await flush_stdio();
    process.exit(1);
  });