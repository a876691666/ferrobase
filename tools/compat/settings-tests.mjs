#!/usr/bin/env node
/**
 * Differential evidence for the settings side-effect endpoints (W14):
 * `POST /api/settings/test/email` and `POST /api/settings/test/s3`.
 *
 * The regular request/response differ in `tests/compat` cannot observe the
 * *side effects* of these two endpoints (an SMTP conversation and a signed
 * S3 probe). This script starts both endpoints against local fakes:
 *
 * * a recording ESMTP server (the same conversation Go/Rust speak for
 *   `settings/test/email`), and
 * * a recording SigV4 S3 server (PUT object -> ListObjectsV2 -> DELETE), which
 *   is what both implementations do for `settings/test/s3`.
 *
 * It then boots the Go PocketBase oracle and the Ferrobase binary on fresh
 * data dirs, points their settings at the fakes, calls both endpoints, and
 * compares (a) the HTTP responses, (b) the normalized SMTP message and (c) the
 * S3 request sequence. Exit code 0 means every compared surface matched.
 *
 *   node tools/compat/settings-tests.mjs
 *   SKIP_BUILD=1 GO_BIN=/tmp/pb-oracle RUST_BIN=target/debug/ferrobase \
 *     node tools/compat/settings-tests.mjs
 */

import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';

const ROOT = path.resolve(import.meta.dirname, '../..');
const env = process.env;
const SKIP_BUILD = env.SKIP_BUILD === '1';
const KEEP = env.KEEP === '1';
const COMPAT_SU_EMAIL = env.COMPAT_SU_EMAIL || 'compat@example.com';
const COMPAT_SU_PASSWORD = env.COMPAT_SU_PASSWORD || 'compat-pass-123';
const HEALTH_TIMEOUT = Number(env.HEALTH_TIMEOUT || 30);

let GO_BIN = env.GO_BIN || path.join(ROOT, 'target/oracle/pocketbase-go');
let RUST_BIN = env.RUST_BIN || path.join(ROOT, 'target/debug/ferrobase');
for (const [name, value] of Object.entries({ GO_BIN, RUST_BIN })) {
  if (!path.isAbsolute(value)) throw new Error(`${name} must be absolute or resolvable`);
}
GO_BIN = path.isAbsolute(GO_BIN) ? GO_BIN : path.join(ROOT, GO_BIN);
RUST_BIN = path.isAbsolute(RUST_BIN) ? RUST_BIN : path.join(ROOT, RUST_BIN);

const rows = [];
const failures = [];
const children = [];
let tmpDir = '';

function check(name, goValue, rustValue, detail = '') {
  const ok = JSON.stringify(goValue) === JSON.stringify(rustValue);
  rows.push({ name, ok, go: goValue, rust: rustValue, detail });
  if (!ok) failures.push({ name, go: goValue, rust: rustValue, detail });
  return ok;
}

function log(...parts) {
  console.log(`==> ${parts.join(' ')}`);
}

async function freePort() {
  const server = net.createServer();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

// ---------------------------------------------------------------------------
// Recording ESMTP fake
// ---------------------------------------------------------------------------

function startSmtpFake() {
  const messages = [];
  const server = net.createServer((socket) => {
    let buffer = '';
    let inData = false;
    let data = [];
    socket.setEncoding('utf8');
    socket.write('220 mock ESMTP\r\n');
    socket.on('data', (chunk) => {
      buffer += chunk;
      let index;
      while ((index = buffer.indexOf('\r\n')) !== -1) {
        const line = buffer.slice(0, index);
        buffer = buffer.slice(index + 2);
        if (inData) {
          if (line === '.') {
            inData = false;
            messages.push(data.join('\r\n'));
            data = [];
            socket.write('250 OK\r\n');
          } else {
            data.push(line);
          }
          continue;
        }
        const command = line.toUpperCase();
        if (command.startsWith('EHLO') || command.startsWith('HELO')) {
          // Advertise no AUTH: the test settings use no credentials.
          socket.write('250-localhost\r\n250 HELP\r\n');
        } else if (command === 'DATA') {
          inData = true;
          socket.write('354 End data with <CR><LF>.<CR><LF>\r\n');
        } else if (command === 'QUIT') {
          socket.write('221 Bye\r\n');
          socket.end();
        } else {
          socket.write('250 OK\r\n');
        }
      }
    });
    socket.on('error', () => {});
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({ server, port: server.address().port, messages });
    });
  });
}

// ---------------------------------------------------------------------------
// Recording S3 fake (SigV4 headers are recorded, not verified)
// ---------------------------------------------------------------------------

function startS3Fake() {
  const requests = [];
  const server = http.createServer((request, response) => {
    const chunks = [];
    request.on('data', (chunk) => chunks.push(chunk));
    request.on('end', () => {
      const url = new URL(request.url, 'http://127.0.0.1');
      const record = {
        method: request.method,
        path: url.pathname,
        query: url.search,
        headers: {
          authorization: request.headers.authorization || '',
          'x-amz-content-sha256': request.headers['x-amz-content-sha256'] || '',
          'x-amz-date': request.headers['x-amz-date'] ? '<date>' : '',
          'content-type': request.headers['content-type'] || '',
          host: request.headers.host || '',
        },
        body: Buffer.concat(chunks).toString('utf8'),
      };
      requests.push(record);
      if (record.method === 'PUT') {
        response.writeHead(200, { ETag: '"mock-etag"', 'Content-Length': '0' });
        response.end();
        return;
      }
      if (record.method === 'DELETE') {
        response.writeHead(204);
        response.end();
        return;
      }
      if (record.method === 'GET' && url.searchParams.get('list-type') === '2') {
        const prefix = url.searchParams.get('prefix') || '';
        const key = `${prefix}test.txt`;
        const body = `<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>compat-bucket</Name>
  <Prefix>${prefix}</Prefix>
  <KeyCount>1</KeyCount>
  <MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>${key}</Key>
    <LastModified>2024-01-01T00:00:00.000Z</LastModified>
    <ETag>&quot;mock-etag&quot;</ETag>
    <Size>4</Size>
    <StorageClass>STANDARD</StorageClass>
  </Contents>
</ListBucketResult>`;
        response.writeHead(200, {
          'Content-Type': 'application/xml',
          'Content-Length': String(Buffer.byteLength(body)),
        });
        response.end(body);
        return;
      }
      response.writeHead(400, { 'Content-Type': 'application/xml' });
      response.end('<Error><Code>BadRequest</Code><Message>unexpected request</Message></Error>');
    });
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({ server, port: server.address().port, requests });
    });
  });
}

// ---------------------------------------------------------------------------
// Servers under test
// ---------------------------------------------------------------------------

function isExecutable(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

function build() {
  if (isExecutable(GO_BIN)) {
    log(`Using Go oracle: ${GO_BIN}`);
  } else {
    throw new Error(
      `Go oracle not found at ${GO_BIN}; set GO_BIN to a PocketBase binary (e.g. /tmp/pb-oracle)`
    );
  }
  if (!SKIP_BUILD) {
    log('Building ferrobase-cli (cargo build -p ferrobase-cli)');
    const result = spawnSync('cargo', ['build', '-p', 'ferrobase-cli'], {
      cwd: ROOT,
      stdio: 'inherit',
    });
    if (result.status !== 0) throw new Error('cargo build -p ferrobase-cli failed');
  }
  if (!isExecutable(RUST_BIN)) {
    throw new Error(`Rust binary not found at ${RUST_BIN}; run cargo build -p ferrobase-cli`);
  }
}

function startServer(label, bin, args, cwd, logFile) {
  const fd = fs.openSync(logFile, 'w');
  const child = spawn(bin, args, { cwd, stdio: ['ignore', fd, fd] });
  children.push(child);
  log(`Starting ${label}`);
  return child;
}

async function waitForHealth(label, url, child, logFile) {
  const deadline = Date.now() + HEALTH_TIMEOUT * 1000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`${label} exited early; see ${logFile}`);
    }
    try {
      const response = await fetch(url, { signal: AbortSignal.timeout(1000) });
      if (response.ok) {
        log(`${label} is healthy`);
        return;
      }
    } catch {
      // not up yet
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error(`${label} did not become healthy; see ${logFile}`);
}

async function stopServer(child) {
  if (!child || child.exitCode !== null) return;
  child.kill('SIGTERM');
  for (let i = 0; i < 50 && child.exitCode === null; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  if (child.exitCode === null) child.kill('SIGKILL');
}

async function request(base, method, pathname, token, body) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers.Authorization = `Bearer ${token}`;
  const response = await fetch(base + pathname, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {
    // non-JSON body
  }
  return { status: response.status, text, json };
}

/** Runs the email + S3 probes against one server and returns its evidence. */
async function probe(label, bin, args, smtpPort, s3Port) {
  const dir = path.join(tmpDir, label);
  const dataDir = path.join(dir, 'data');
  const cwd = path.join(dir, 'cwd');
  const logFile = path.join(dir, 'server.log');
  fs.mkdirSync(dataDir, { recursive: true });
  fs.mkdirSync(cwd, { recursive: true });

  const seed = spawnSync(
    bin,
    label === 'go'
      ? ['superuser', 'upsert', COMPAT_SU_EMAIL, COMPAT_SU_PASSWORD, '--dir', dataDir]
      : ['superuser', '--dir', dataDir, 'upsert', COMPAT_SU_EMAIL, COMPAT_SU_PASSWORD],
    { stdio: 'ignore' }
  );
  if (seed.status !== 0) throw new Error(`failed to seed the ${label} superuser`);

  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  const child = startServer(label, bin, args(port, dataDir), cwd, logFile);
  await waitForHealth(label, `${base}/api/health`, child, logFile);

  const login = await request(
    base,
    'POST',
    '/api/collections/_superusers/auth-with-password',
    null,
    { identity: COMPAT_SU_EMAIL, password: COMPAT_SU_PASSWORD }
  );
  if (login.status !== 200) throw new Error(`${label} superuser login failed: ${login.text}`);
  const token = login.json.token;

  const settings = await request(base, 'PATCH', '/api/settings', token, {
    smtp: {
      enabled: true,
      host: '127.0.0.1',
      port: smtpPort,
      tls: false,
      localName: 'localhost',
      authMethod: '',
      username: '',
      password: '',
    },
    s3: {
      enabled: true,
      bucket: 'compat-bucket',
      region: 'us-east-1',
      endpoint: `http://127.0.0.1:${s3Port}`,
      accessKey: 'compat-key',
      secret: 'compat-secret',
      forcePathStyle: true,
    },
  });
  if (settings.status !== 200) throw new Error(`${label} settings save failed: ${settings.text}`);

  const smtpBefore = globalThis.__smtp.messages.length;
  const s3Before = globalThis.__s3.requests.length;

  const email = await request(base, 'POST', '/api/settings/test/email', token, {
    email: 'compat@example.com',
    template: 'verification',
    collection: '',
  });
  const s3 = await request(base, 'POST', '/api/settings/test/s3', token, {
    filesystem: 'storage',
  });

  // Give the fakes a moment to flush the in-flight conversation.
  await new Promise((resolve) => setTimeout(resolve, 300));

  const messages = globalThis.__smtp.messages.slice(smtpBefore);
  const s3Requests = globalThis.__s3.requests.slice(s3Before);

  await stopServer(child);
  return { email, s3, messages, s3Requests, logFile };
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

/** Keeps the semantically meaningful fields of an RFC822 message. */
function normalizeSmtpMessage(raw) {
  const lines = raw.split('\r\n');
  const headers = [];
  const body = [];
  let inBody = false;
  for (const line of lines) {
    if (!inBody && line === '') {
      inBody = true;
      continue;
    }
    if (!inBody) {
      const name = line.slice(0, line.indexOf(':')).toLowerCase();
      if (
        [
          'date',
          'message-id',
          'mime-version',
          'content-type',
          'content-transfer-encoding',
          'x-mailer',
        ].includes(name)
      ) {
        continue;
      }
      headers.push(line.replace(/boundary="[^"]*"/g, 'boundary="<boundary>"'));
    } else {
      body.push(line);
    }
  }
  const normalizedBody = body
    .join('\n')
    // Undo quoted-printable soft line breaks, then the escapes themselves.
    .replace(/=\n/g, '')
    .replace(/=[0-9A-F]{2}/g, '')
    // Verification/reset JWTs and the generated record ids are volatile.
    .replace(/[A-Za-z0-9_-]{16,}/g, '<token>')
    .replace(/boundary="[^"]*"/g, 'boundary="<boundary>"')
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line !== '' && !/^--+[A-Za-z0-9-]*$/.test(line))
    .join('\n');
  const sortedHeaders = headers.map((line) => line.replace(/\s+/g, ' ').trim()).sort();
  return { headers: sortedHeaders, body: normalizedBody };
}

function normalizeS3Request(request) {
  const prefixMatch = /prefix=([^&]*)/.exec(request.query);
  return {
    method: request.method,
    // The random 5-character test prefix is masked; bucket/key shape is kept.
    path: request.path.replace(/(\/pb_settings_test_)[^/]+?(\/?test\.txt)$/, '$1<rand>$2'),
    query: request.query
      .replace(/prefix=([^&]*)/, 'prefix=<rand>')
      .split('&')
      .filter((part) => part !== '')
      .sort(),
    authorization: request.headers.authorization.startsWith('AWS4-HMAC-SHA256 Credential=')
      ? `AWS4-HMAC-SHA256 Credential=${request.headers.authorization
          .split('Credential=')[1]
          .split('/')[0]}`
      : '',
    sha256: request.headers['x-amz-content-sha256'],
    signedDate: request.headers['x-amz-date'],
    contentType: request.headers['content-type'],
    body: request.body,
  };
}

async function main() {
  build();
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-settings-'));

  const smtp = await startSmtpFake();
  const s3 = await startS3Fake();
  globalThis.__smtp = smtp;
  globalThis.__s3 = s3;
  log(`SMTP fake on 127.0.0.1:${smtp.port}, S3 fake on 127.0.0.1:${s3.port}`);

  const go = await probe(
    'go',
    GO_BIN,
    (port, dataDir) => [
      'serve',
      `--http=127.0.0.1:${port}`,
      `--dir=${dataDir}`,
    ],
    smtp.port,
    s3.port
  );
  const rust = await probe(
    'rust',
    RUST_BIN,
    (port, dataDir) => ['serve', '--http', `127.0.0.1:${port}`, '--dir', dataDir],
    smtp.port,
    s3.port
  );

  check('email.status', go.email.status, rust.email.status);
  check('email.body', go.email.json, rust.email.json);
  check('s3.status', go.s3.status, rust.s3.status);
  check('s3.body', go.s3.json, rust.s3.json);

  check('smtp.message_count', go.messages.length, rust.messages.length);
  const goMessage = go.messages[0] ? normalizeSmtpMessage(go.messages[0]) : null;
  const rustMessage = rust.messages[0] ? normalizeSmtpMessage(rust.messages[0]) : null;
  check('smtp.headers', goMessage?.headers, rustMessage?.headers);
  check('smtp.body', goMessage?.body, rustMessage?.body);

  check(
    's3.request_count',
    go.s3Requests.length,
    rust.s3Requests.length
  );
  check(
    's3.requests',
    go.s3Requests.map(normalizeS3Request),
    rust.s3Requests.map(normalizeS3Request)
  );

  const width = Math.max(...rows.map((row) => row.name.length));
  for (const row of rows) {
    console.log(
      `${row.ok ? 'PASS' : 'FAIL'} ${row.name.padEnd(width)} ${
        row.ok ? '' : `go=${JSON.stringify(row.go)} rust=${JSON.stringify(row.rust)}`
      }`
    );
  }

  if (failures.length > 0) {
    console.log('\nFull evidence:');
    console.log(
      JSON.stringify(
        {
          go: {
            email: go.email,
            s3: go.s3,
            smtp: go.messages.map(normalizeSmtpMessage),
            s3Requests: go.s3Requests.map(normalizeS3Request),
          },
          rust: {
            email: rust.email,
            s3: rust.s3,
            smtp: rust.messages.map(normalizeSmtpMessage),
            s3Requests: rust.s3Requests.map(normalizeS3Request),
          },
        },
        null,
        2
      )
    );
    process.exitCode = 1;
  }
  console.log(`\n${rows.length - failures.length}/${rows.length} settings side-effect checks passed`);
}

function cleanup() {
  for (const child of children) {
    if (child.exitCode === null) child.kill('SIGKILL');
  }
  if (globalThis.__smtp) globalThis.__smtp.server.close();
  if (globalThis.__s3) globalThis.__s3.server.close();
  if (tmpDir) {
    if (KEEP) log(`KEEP=1: temp dir kept at ${tmpDir}`);
    else fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

try {
  await main();
} catch (error) {
  console.error(`error: ${error.stack || error.message}`);
  process.exitCode = 1;
} finally {
  cleanup();
}