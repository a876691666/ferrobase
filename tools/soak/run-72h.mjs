#!/usr/bin/env node
/**
 * Ferrobase 72-hour soak launcher (Node.js 22 ESM, built-in modules only).
 *
 * Starts a Ferrobase server on 127.0.0.1:18100 with a dedicated data directory,
 * then starts tools/soak/soak.mjs with --duration 259200 as a detached
 * background process. Both processes write logs/pids under the run root so
 * they survive this launcher.
 *
 * This launcher does NOT run the 72 hours itself; it is the documented launcher
 * for a long-lived host. A short smoke run uses the same harness directly (see
 * docs/audit/soak.md).
 *
 * Usage:
 *   tools/soak/run-72h.mjs [options]
 *
 *   --root DIR             run root (default /var/lib/ferrobase-soak)
 *   --port N               HTTP port (default 18100)
 *   --duration SECONDS     harness duration (default 259200 = 72h)
 *   --workers N            worker loops (default 8)
 *   --realtime-clients N   SSE clients (default 2)
 *   --target-rps N         global request cap (default 50; 0 = unthrottled)
 *   --admin-email EMAIL    superuser email (default soak-admin@example.com)
 *   --admin-password PASS  superuser password (default: generated, stored 0600)
 *   --binary PATH          Ferrobase binary (default target/release/ferrobase)
 *   --backup-cron EXPR     5-field cron (default "*\/5 * * * *")
 *   --resume               continue the latest run (same JSONL + state)
 *   --harness-only         do not start/stop the server (systemd owns it)
 *   --logs-max-days N      settings.logs.maxDays applied by the harness
 *                          (default 1, bounds auxiliary.db growth)
 *   -h, --help
 *
 * Environment overrides: SOAK_ROOT, SOAK_NODE, FERROBASE_BIN,
 * SOAK_ADMIN_EMAIL, SOAK_ADMIN_PASSWORD, SOAK_RESUME_DIR.
 * SOAK_NODE replaces the old SOAK_PYTHON interpreter override.
 *
 * Host requirements (see docs/audit/soak.md §72h runbook):
 *   * Linux x86_64/arm64, 2+ vCPU, >= 4 GB RAM, >= 50 GB free on the run root
 *   * ulimit -n >= 65536 (systemd: LimitNOFILE=65536)
 *   * clock synchronised (the runbook compares UTC timestamps)
 *   * the host must not suspend for 72 h; watchdog/restart is fine because the
 *     harness is resumable (`--resume`).
 *   * one Ferrobase process per data directory (SQLite WAL, no replicas).
 *
 * Disk estimate at the default 50 rps:
 *   ~850 B of request log per request => ~43 KB/s => ~3.7 GB/day.
 *   logs.maxDays=1 caps auxiliary.db near ~4 GB; backups (cronMaxKeep=2) can
 *   each approach that size, plus temporary archive space. Budget ~20 GB for
 *   logs+backups and keep 50 GB free for headroom and a restore copy.
 */

import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import http from 'node:http';
import https from 'node:https';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, '..', '..');
const SOAK_JS = path.join(SCRIPT_DIR, 'soak.mjs');
const NODE_BIN = process.env.SOAK_NODE || process.execPath;
const SELF = process.argv[1] || path.join(SCRIPT_DIR, 'run-72h.mjs');

const USAGE = `Ferrobase 72-hour soak launcher.

Starts a Ferrobase server on 127.0.0.1:18100 with a dedicated data directory,
then starts tools/soak/soak.mjs with --duration 259200 as a detached
background process. Both processes write logs/pids under the run root so
they survive this launcher.

This launcher does NOT run the 72 hours itself; it is the documented launcher
for a long-lived host. A short smoke run uses the same harness directly (see
docs/audit/soak.md).

Usage:
  tools/soak/run-72h.mjs [options]

  --root DIR             run root (default /var/lib/ferrobase-soak)
  --port N               HTTP port (default 18100)
  --duration SECONDS     harness duration (default 259200 = 72h)
  --workers N            worker loops (default 8)
  --realtime-clients N   SSE clients (default 2)
  --target-rps N         global request cap (default 50; 0 = unthrottled)
  --admin-email EMAIL    superuser email (default soak-admin@example.com)
  --admin-password PASS  superuser password (default: generated, stored 0600)
  --binary PATH          Ferrobase binary (default target/release/ferrobase)
  --backup-cron EXPR     5-field cron (default "*/5 * * * *")
  --resume               continue the latest run (same JSONL + state)
  --harness-only         do not start/stop the server (systemd owns it)
  --logs-max-days N      settings.logs.maxDays applied by the harness
                         (default 1, bounds auxiliary.db growth)
  -h, --help

Environment overrides: SOAK_ROOT, SOAK_NODE, FERROBASE_BIN,
SOAK_ADMIN_EMAIL, SOAK_ADMIN_PASSWORD, SOAK_RESUME_DIR.

Host requirements (see docs/audit/soak.md §72h runbook):
  * Linux x86_64/arm64, 2+ vCPU, >= 4 GB RAM, >= 50 GB free on the run root
  * ulimit -n >= 65536 (systemd: LimitNOFILE=65536)
  * clock synchronised (the runbook compares UTC timestamps)
  * the host must not suspend for 72 h; watchdog/restart is fine because the
    harness is resumable (\`--resume\`).
  * one Ferrobase process per data directory (SQLite WAL, no replicas).

Disk estimate at the default 50 rps:
  ~850 B of request log per request => ~43 KB/s => ~3.7 GB/day.
  logs.maxDays=1 caps auxiliary.db near ~4 GB; backups (cronMaxKeep=2) can
  each approach that size, plus temporary archive space. Budget ~20 GB for
  logs+backups and keep 50 GB free for headroom and a restore copy.
`;

class ExitError extends Error {
  constructor(message, code = 1) {
    super(message);
    this.code = code;
  }
}

function fail(message, code = 1) {
  throw new ExitError(`error: ${message}`, code);
}

function utc_stamp() {
  const iso = new Date().toISOString();
  const [datePart, timePart] = iso.split('T');
  return `${datePart.replace(/-/g, '')}T${timePart.slice(0, 8).replace(/:/g, '')}Z`;
}

function sleep(seconds) {
  return new Promise((resolve) => setTimeout(resolve, Math.max(0, seconds) * 1000));
}

function resolve_executable(command) {
  if (!command) return null;
  if (command.includes('/')) {
    try {
      fs.accessSync(command, fs.constants.X_OK);
      return path.resolve(command);
    } catch {
      return null;
    }
  }
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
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

function is_alive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

function read_pid(filePath) {
  try {
    const text = fs.readFileSync(filePath, 'utf8').trim();
    return Number.parseInt(text, 10);
  } catch {
    return Number.NaN;
  }
}

async function health_ok(healthUrl) {
  return new Promise((resolve) => {
    let settled = false;
    const done = (value) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };
    let url;
    try {
      url = new URL(healthUrl);
    } catch {
      done(false);
      return;
    }
    const transport = url.protocol === 'https:' ? https : http;
    let req;
    try {
      req = transport.request({
        hostname: url.hostname.replace(/^\[|\]$/g, ''),
        port: url.port || (url.protocol === 'https:' ? 443 : 80),
        path: `${url.pathname}${url.search}`,
        method: 'GET',
        agent: false,
        timeout: 2000,
      }, (res) => {
        res.resume();
        done(res.statusCode === 200);
      });
    } catch {
      done(false);
      return;
    }
    req.on('timeout', () => {
      req.destroy();
      done(false);
    });
    req.on('error', () => done(false));
    req.end();
  });
}

async function wait_health(healthUrl) {
  const deadline = Date.now() + 45 * 1000;
  while (Date.now() < deadline) {
    if (await health_ok(healthUrl)) return true;
    await sleep(0.5);
  }
  return false;
}

function tail_lines(filePath, count) {
  try {
    const text = fs.readFileSync(filePath, 'utf8');
    const lines = text.split(/\r?\n/);
    if (lines.length && lines[lines.length - 1] === '') lines.pop();
    return lines.slice(-count);
  } catch {
    return [];
  }
}

function latest_run_dir(root) {
  let entries;
  try {
    entries = fs.readdirSync(root);
  } catch {
    return null;
  }
  let best = null;
  let bestMtime = -Infinity;
  for (const name of entries) {
    if (!name.startsWith('run-')) continue;
    const full = path.join(root, name);
    try {
      const stat = fs.statSync(full);
      if (stat.mtimeMs > bestMtime) {
        bestMtime = stat.mtimeMs;
        best = full;
      }
    } catch {
      // ignore entries that vanish while scanning
    }
  }
  return best;
}

let foreground_child = null;

function run_foreground(command, argv, stdio) {
  return new Promise((resolve, reject) => {
    let child;
    try {
      child = spawn(command, argv, { stdio });
    } catch (err) {
      reject(err);
      return;
    }
    foreground_child = child;
    child.on('error', (err) => {
      foreground_child = null;
      reject(err);
    });
    child.on('exit', (code, signal) => {
      foreground_child = null;
      resolve(code === null ? (signal ? 1 : 1) : code);
    });
  });
}

function parse_options(argv) {
  const options = {
    root: process.env.SOAK_ROOT || '/var/lib/ferrobase-soak',
    port: '18100',
    duration: '259200',
    workers: '8',
    realtime_clients: '2',
    target_rps: '50',
    admin_email: process.env.SOAK_ADMIN_EMAIL || 'soak-admin@example.com',
    admin_password: process.env.SOAK_ADMIN_PASSWORD || '',
    binary: process.env.FERROBASE_BIN || path.join(REPO_ROOT, 'target', 'release', 'ferrobase'),
    backup_cron: '*/5 * * * *',
    logs_max_days: '1',
    resume: false,
    harness_only: false,
  };
  const valueOptions = new Map([
    ['--root', 'root'],
    ['--port', 'port'],
    ['--duration', 'duration'],
    ['--workers', 'workers'],
    ['--realtime-clients', 'realtime_clients'],
    ['--target-rps', 'target_rps'],
    ['--admin-email', 'admin_email'],
    ['--admin-password', 'admin_password'],
    ['--binary', 'binary'],
    ['--backup-cron', 'backup_cron'],
    ['--logs-max-days', 'logs_max_days'],
  ]);
  const flagOptions = new Map([
    ['--resume', 'resume'],
    ['--harness-only', 'harness_only'],
  ]);
  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index];
    if (token === '-h' || token === '--help') {
      process.stdout.write(USAGE);
      process.exit(0);
    }
    if (valueOptions.has(token)) {
      if (index + 1 >= argv.length) {
        throw new ExitError(`unknown option: ${token}`, 2);
      }
      options[valueOptions.get(token)] = argv[index + 1];
      index += 1;
    } else if (flagOptions.has(token)) {
      options[flagOptions.get(token)] = true;
    } else {
      throw new ExitError(`unknown option: ${token}`, 2);
    }
  }
  return options;
}

async function main(argv) {
  const options = parse_options(argv);
  const {
    root, port, duration, workers, target_rps: targetRps,
    admin_email: adminEmail, binary, backup_cron: backupCron,
    logs_max_days: logsMaxDays, resume, harness_only: harnessOnly,
  } = options;
  let adminPassword = options.admin_password;
  const realtimeClients = options.realtime_clients;

  if (!resolve_executable(NODE_BIN)) fail(`${NODE_BIN} not found`);
  if (!fs.existsSync(SOAK_JS)) fail(`${SOAK_JS} missing`);
  if (!harnessOnly) {
    try {
      fs.accessSync(binary, fs.constants.X_OK);
    } catch {
      fail(`binary not executable: ${binary}`);
    }
  }

  fs.mkdirSync(root, { recursive: true });
  try {
    fs.chmodSync(root, 0o700);
  } catch {
    // best effort, like `chmod 700 "$ROOT" 2>/dev/null || true`
  }
  const dataDir = path.join(root, 'data');
  const baseUrl = `http://127.0.0.1:${port}`;
  const healthUrl = `${baseUrl}/api/health`;
  const serverLog = path.join(root, 'server.log');
  const serverPidFile = path.join(root, 'server.pid');

  // --- admin password -----------------------------------------------------
  if (!adminPassword) {
    const passFile = path.join(root, 'admin-password');
    if (fs.existsSync(passFile)) {
      adminPassword = fs.readFileSync(passFile, 'utf8').replace(/\n+$/, '');
    } else {
      adminPassword = `soak-${randomBytes(18).toString('base64url')}`;
      fs.writeFileSync(passFile, `${adminPassword}\n`, { mode: 0o600 });
      try {
        fs.chmodSync(passFile, 0o600);
      } catch {
        // best effort
      }
    }
  }

  // --- server -------------------------------------------------------------
  let serverStarted = false;
  if (!harnessOnly) {
    if (await health_ok(healthUrl)) {
      process.stdout.write(`server already healthy on ${baseUrl}; reusing it\n`);
    } else {
      if (fs.existsSync(serverPidFile)) {
        const pid = read_pid(serverPidFile);
        if (is_alive(pid)) {
          fail(`pid ${pid} is alive but ${healthUrl} is not healthy`);
        }
      }
      process.stdout.write(`creating superuser ${adminEmail} (idempotent upsert)\n`);
      const upsertCode = await run_foreground(binary,
        ['superuser', 'upsert', adminEmail, adminPassword, '--dir', dataDir],
        ['inherit', 'ignore', 'inherit']);
      if (upsertCode !== 0) return upsertCode;

      process.stdout.write(`starting server on ${baseUrl} (data=${dataDir})\n`);
      const logFd = fs.openSync(serverLog, 'a');
      let child;
      try {
        child = spawn(binary, ['serve', '--http', `127.0.0.1:${port}`, '--dir', dataDir], {
          detached: true,
          stdio: ['ignore', logFd, logFd],
        });
      } finally {
        fs.closeSync(logFd);
      }
      await new Promise((resolve) => {
        let settled = false;
        const done = () => {
          if (settled) return;
          settled = true;
          resolve();
        };
        child.once('spawn', done);
        child.once('error', done);
      });
      if (!child.pid) fail(`cannot start ${binary}`);
      fs.writeFileSync(serverPidFile, `${child.pid}\n`);
      child.unref();
      serverStarted = true;
      if (!(await wait_health(healthUrl))) {
        fail(`server did not become healthy; see ${serverLog}`);
      }
    }
  } else {
    if (!(await health_ok(healthUrl))) {
      fail(`--harness-only but ${healthUrl} is not healthy`);
    }
    process.stdout.write('harness-only mode: using the server managed outside this launcher\n');
  }

  // --- harness run directory / JSONL rotation -----------------------------
  let runDir;
  if (resume) {
    if (process.env.SOAK_RESUME_DIR) {
      runDir = process.env.SOAK_RESUME_DIR;
    } else {
      runDir = latest_run_dir(root);
    }
    if (!runDir || !fs.existsSync(path.join(runDir, 'metrics.jsonl.state.json'))) {
      fail(`--resume needs an existing run dir with metrics.jsonl.state.json under ${root}`);
    }
    const harnessPidFile = path.join(runDir, 'harness.pid');
    if (fs.existsSync(harnessPidFile) && is_alive(read_pid(harnessPidFile))) {
      fail(`harness already running (pid ${read_pid(harnessPidFile)})`);
    }
    process.stdout.write(`resuming run dir: ${runDir}\n`);
  } else {
    runDir = path.join(root, `run-${utc_stamp()}`);
    fs.mkdirSync(runDir, { recursive: true });
    // A new run always gets a new run dir; rotate only an unlikely same-second
    // collision so the harness never appends to an unrelated JSONL.
    const jsonl = path.join(runDir, 'metrics.jsonl');
    if (fs.existsSync(jsonl)) {
      fs.renameSync(jsonl, `${jsonl}.prev-${utc_stamp()}`);
    }
  }

  const jsonlPath = path.join(runDir, 'metrics.jsonl');
  const reportPath = path.join(runDir, 'report');
  const harnessLog = path.join(runDir, 'harness.log');

  // --- harness ------------------------------------------------------------
  const harnessArgv = [
    SOAK_JS,
    '--base-url', baseUrl,
    '--duration', duration,
    '--workers', workers,
    '--realtime-clients', realtimeClients,
    '--target-rps', targetRps,
    '--admin-email', adminEmail,
    '--admin-password', adminPassword,
    '--backup-cron', backupCron,
    '--backup-max-keep', '2',
    '--logs-max-days', logsMaxDays,
    '--jsonl', jsonlPath,
    '--report', reportPath,
    '--data-dir', dataDir,
  ];
  if (resume) harnessArgv.push('--resume');

  process.stdout.write(`starting soak harness: duration=${duration}s `
    + `workers=${workers} realtime=${realtimeClients} target_rps=${targetRps}\n`);
  const harnessLogFd = fs.openSync(harnessLog, 'a');
  let harness;
  try {
    harness = spawn(NODE_BIN, harnessArgv, {
      detached: true,
      stdio: ['ignore', harnessLogFd, harnessLogFd],
    });
  } finally {
    fs.closeSync(harnessLogFd);
  }
  await new Promise((resolve) => {
    let settled = false;
    const done = () => {
      if (settled) return;
      settled = true;
      resolve();
    };
    harness.once('spawn', done);
    harness.once('error', done);
  });
  if (!harness.pid) fail(`cannot start ${NODE_BIN} ${SOAK_JS}`);
  const harnessPid = harness.pid;
  fs.writeFileSync(path.join(runDir, 'harness.pid'), `${harnessPid}\n`);
  harness.unref();

  await sleep(3);
  if (!is_alive(harnessPid)) {
    process.stderr.write(`error: harness exited immediately; tail of ${harnessLog}:\n`);
    for (const line of tail_lines(harnessLog, 30)) {
      process.stderr.write(`${line}\n`);
    }
    return 1;
  }

  const serverPid = fs.existsSync(serverPidFile)
    ? fs.readFileSync(serverPidFile, 'utf8').trim()
    : 'external/managed';

  process.stdout.write(`
==================== Ferrobase soak launched ====================
run root      : ${root}
data dir      : ${dataDir}
run dir       : ${runDir}
jsonl         : ${jsonlPath}
report        : ${reportPath}.json / ${reportPath}.md
harness log   : ${harnessLog}
server log    : ${serverLog}
harness pid   : ${harnessPid}  (${path.join(runDir, 'harness.pid')})
server pid    : ${serverPid}
duration      : ${duration}s  (target-rps=${targetRps})
backup cron   : ${backupCron}  (cronMaxKeep=2)
admin         : ${adminEmail}  (password: ${path.join(root, 'admin-password')} or --admin-password)

Inspect:
  tail -f "${harnessLog}"
  tail -f "${serverLog}"
  tail -f "${jsonlPath}"
  curl -sS "${baseUrl}/api/health"
  # backup list/download need a superuser token + file token:
  #   POST ${baseUrl}/api/collections/_superusers/auth-with-password
  #   POST ${baseUrl}/api/files/token, then GET /api/backups/<key>?token=<t>

Stop gracefully (SIGINT flushes JSONL and writes the partial report):
  kill -INT $(cat "${path.join(runDir, 'harness.pid')}")    # wait for "overall:" in harness.log
  kill -TERM $(cat "${serverPidFile}")       # server handles SIGTERM like Ctrl+C

Resume after a crash/reboot (server is restarted if needed):
  ${SELF} --root "${root}" --resume
  # use the same --duration: the harness only runs the remaining seconds.

Acceptance checklist for the 72h run (all must hold; report.json
"acceptance" encodes the same checks):
  [ ] zero unexplained 5xx (server_5xx == 0)
  [ ] error rate < 0.1 %, excluding the deliberate negative probes
  [ ] realtime delivery >= 99.9 %, reconnects explained
  [ ] RSS growth < 20 % (warm 60 s -> end)
  [ ] no fd growth (end <= warm + 8)
  [ ] PRAGMA integrity_check == ok, WAL present
  [ ] record count consistent (initial + created - deleted == API == SQLite)
  [ ] backups created by cron (auto >= 1, cronMaxKeep retention holds)
  [ ] downloaded archive: zip ok, contains data.db, extracted integrity ok
  [ ] server healthy at the end, no thread exceptions
  [ ] disk never exhausted; runbook kept the JSONL + report

Host requirements:
  * 2+ vCPU, >= 4 GB RAM, >= 50 GB free on ${root}
  * LimitNOFILE=65536
  * no host suspend during the run; resumable if it restarts
  * one ferrobase process per data directory (SQLite WAL)

systemd-friendly invocation (if you prefer systemd to own the server):
  # run the server under your normal unit, then:
  ${SELF} --harness-only --root "${root}" --port "${port}"
=================================================================
`);

  if (serverStarted) {
    process.stdout.write(`server started by this script (pid ${serverPid}).\n`);
  }
  return 0;
}

// Detached children are intentionally left running on interruption (the old
// shell launcher used nohup, so Ctrl+C stopped only the launcher itself).
function install_signal_handlers() {
  const handler = (signalName) => {
    if (foreground_child && !foreground_child.killed) {
      try {
        foreground_child.kill('SIGTERM');
      } catch {
        // ignore
      }
    }
    process.stderr.write(`\ninterrupted by ${signalName}; `
      + 'detached harness/server keep running\n');
    process.exit(signalName === 'SIGINT' ? 130 : 143);
  };
  process.on('SIGINT', () => handler('SIGINT'));
  process.on('SIGTERM', () => handler('SIGTERM'));
}

install_signal_handlers();

main(process.argv.slice(2))
  .then((code) => {
    process.exitCode = code;
  })
  .catch((err) => {
    if (err instanceof ExitError) {
      process.stderr.write(`${err.message}\n`);
      process.exitCode = err.code;
    } else {
      process.stderr.write(`error: ${err.message}\n`);
      process.exitCode = 1;
    }
  });