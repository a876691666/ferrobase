#!/usr/bin/env node
/**
 * Differential API contract runner for Ferrobase vs PocketBase.
 *
 * The runner replays a list of HTTP cases against two servers (the Go
 * PocketBase oracle and the Rust Ferrobase binary), then compares:
 *
 * * the status code (and optionally the status the oracle is expected to return),
 * * a selected set of response headers (security headers, CORS/Vary,
 *   content-type and, when both sides sent a body, content-length),
 * * the response body (parsed JSON by default, raw text when it is not JSON).
 *
 * Volatile values are normalized before the comparison so that generated ids,
 * timestamps and tokens do not cause false failures.  Known, deliberate gaps can
 * be marked `xfail`; the runner then *verifies* that the failure is still the
 * expected one instead of hiding it.
 *
 * Stateful cases (auth, relations, uploads) use **fixtures**: a declarative list
 * of setup requests executed once per server before the cases of that file.
 * Fixture responses can be mined for variables (`"extract": {"token": "token"}`)
 * which later fixtures/cases reference as `${token}`.  Variables are resolved
 * per side, so the oracle and Ferrobase may receive their own ids/tokens while
 * the compared responses stay identical.  Two builtin variables are always
 * available: `${su_email}` and `${su_password}` (the superuser seeded by
 * `tools/compat/oracle.mjs`).
 *
 * Cases and fixtures may also send a real `multipart/form-data` request, which
 * is needed to cover record file uploads (see `buildRequestBody`).
 *
 * Realtime/SSE is intentionally **not** covered here: the runner is a strict
 * request/response differ and does not keep a streaming connection open.  It is
 * tracked separately by `crates/ferrobase-realtime` tests.
 *
 * Node differential runner (Node 22, built-ins only): the CLI
 * surface, defaults, case/golden schema, fixture variable substitution,
 * multipart encoding, normalization, xfail semantics, output text and exit
 * codes are unchanged. The transport is `node:http`/`node:https` rather than
 * `fetch` on purpose: the harness must observe the wire contract the way the
 * Python runner did (no redirect following, repeated response headers kept as
 * separate values — PocketBase answers CORS preflights with three `Vary`
 * headers and the golden schema stores each one — and no automatic
 * decompression), and `fetch`'s `Headers` collapses repeated fields.
 *
 * `COMPAT_USER_AGENT` is sent because the checked-in golden files for the
 * `/api/logs` cases record the request logger's `userAgent` field. A live
 * oracle-vs-Ferrobase run compares two servers that both see this runner, so
 * the value only matters for `--golden`; keeping it stable avoids golden drift.
 *
 * Run from anywhere:
 *
 *     node tests/compat/diff-api.mjs --go http://127.0.0.1:18090 --rust http://127.0.0.1:18091
 *
 * See `tests/compat/README.md` for the case-file schema.
 */

import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { startFakeOAuth2Provider } from './fake-oauth2-provider.mjs';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_CASES_DIR = path.join(SCRIPT_DIR, 'cases');
const DEFAULT_GOLDEN_DIR = path.join(SCRIPT_DIR, 'golden');

const VOLATILE_SENTINEL = '<volatile>';

/** JSON keys whose values are replaced by `<volatile>` on both sides. */
const DEFAULT_NORMALIZE_KEYS = [
  'id',
  'created',
  'updated',
  'token',
  'adminToken',
  'refreshToken',
  'accessToken',
];

/** Named normalizers applied to string values, in order. */
const DEFAULT_NORMALIZERS = ['mask_ids', 'mask_timestamps', 'mask_jwt'];

/** Headers compared for every case unless the case overrides them. */
const DEFAULT_COMPARE_HEADERS = [
  'content-type',
  'x-xss-protection',
  'x-content-type-options',
  'x-frame-options',
  'cross-origin-opener-policy',
  'vary',
  'access-control-allow-origin',
  'access-control-allow-methods',
  'access-control-allow-headers',
  'access-control-expose-headers',
  'access-control-max-age',
  'allow',
];

/** Response headers that are always treated as volatile. */
const VOLATILE_HEADERS = ['date'];

/**
 * Transport-level headers that are not part of the application contract and
 * are therefore not stored in golden files.
 */
const TRANSPORT_HEADERS = ['connection', 'keep-alive', 'proxy-connection', 'transfer-encoding'];

const JSON_BODY_MODES = ['auto', 'json', 'text', 'none'];

/**
 * Deterministic multipart boundary: requests are not compared byte-for-byte,
 * but a fixed boundary keeps failures reproducible. `FormData` would generate a
 * random boundary and reorder parts, so the body is encoded byte-for-byte like
 * the Python runner did.
 */
const MULTIPART_BOUNDARY = '----ferrobase-compat-boundary';

/**
 * Request `User-Agent` recorded in the checked-in `/api/logs` goldens. See the
 * module comment: changing it makes those golden bodies drift.
 */
const COMPAT_USER_AGENT = 'ferrobase-compat/1.0';

const PLACEHOLDER_RE = /\$\{([A-Za-z0-9_][A-Za-z0-9_.-]*)\}/g;

const MISSING = Symbol('missing');

/** `filename="..."` parameter inside a `Content-Disposition` header. */
const DISPOSITION_FILENAME_RE = /filename="[^"]*"/g;

const ID_RE = /^[a-z0-9]{15}$/;
/** PocketBase custom-collection ids (`pbc_` + digits). */
const COLLECTION_ID_RE = /^pbc_[0-9]+$/;
/** Random view-preview collection names (`temp_view_<5 chars>`). */
const TEMP_VIEW_RE = /^temp_view_[A-Za-z0-9]{5}$/;
const TIMESTAMP_RE = /^\p{Nd}{4}-\p{Nd}{2}-\p{Nd}{2}[ T]\p{Nd}{2}:\p{Nd}{2}:\p{Nd}{2}(?:\.\p{Nd}{1,6})?Z$/u;
const JWT_RE = /^[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+$/;

/** PocketBase-normalized upload name: snake-cased stem + `_<10 [a-z0-9]>` + ext. */
const FILE_NAME_RE = /^[a-z0-9]+(?:_[a-z0-9]+)*_[a-z0-9]{10}\.[a-z0-9]+$/;

/** Absolute `<...>/backups/<key>` prefix inside Go's local blob driver errors. */
const BACKUP_PATH_RE = /[^\s"]*\/backups\//g;

/** Random suffix inserted by Go's `normalizeName` before the extension. */
const UPLOAD_SUFFIX_RE = /_[a-z0-9]{10}(?=\.zip)/g;

/** Same generated-name shape as FILE_NAME_RE but anywhere inside a string. */
const FILE_NAME_TOKEN_RE = /[a-z0-9]+(?:_[a-z0-9]+)*_[a-z0-9]{10}\.[a-z0-9]+/g;

// ---------------------------------------------------------------------------
// Python-compatible helpers
// ---------------------------------------------------------------------------

// `str.isspace()` / `str.strip()` / `str.splitlines()` use this character set,
// which is wider than JavaScript's `\s` (it includes \x1c-\x1f, NEL and U+2028).
const PY_WS_CLASS =
  '\\t\\n\\v\\f\\r\\x1c-\\x1f \\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000';
const PY_WS_RUN = new RegExp(`[${PY_WS_CLASS}]+`, 'gu');
const PY_LSTRIP_RE = new RegExp(`^[${PY_WS_CLASS}]+`, 'u');
const PY_STRIP_RE = new RegExp(`^[${PY_WS_CLASS}]+|[${PY_WS_CLASS}]+$`, 'gu');

function pyStrip(text) {
  PY_STRIP_RE.lastIndex = 0;
  return text.replace(PY_STRIP_RE, '');
}

function pyLstrip(text) {
  return text.replace(PY_LSTRIP_RE, '');
}

/**
 * Python truthiness, needed wherever the original code used `value or default`:
 * JavaScript treats `[]`/`{}` as truthy and Python does not (and vice versa for
 * `0`/`''`, which both agree on).
 */
function pyTruthy(value) {
  if (value === null || value === undefined || value === false) return false;
  if (value === 0 || value === '') return false;
  if (Array.isArray(value)) return value.length > 0;
  if (isPlainObject(value)) return Object.keys(value).length > 0;
  return true;
}

/** Python `value or fallback`. */
function pyOr(value, fallback) {
  return pyTruthy(value) ? value : fallback;
}

/** Python `dict.get(key, fallback)`: a stored `null` is returned, not the default. */
function getDefault(object, key, fallback) {
  return Object.prototype.hasOwnProperty.call(object, key) ? object[key] : fallback;
}

/** Compare like Python's `sorted()` on `str`: by code point, not UTF-16 unit. */
function compareCodePoints(a, b) {
  const left = Array.from(a);
  const right = Array.from(b);
  const length = Math.min(left.length, right.length);
  for (let i = 0; i < length; i += 1) {
    const diff = left[i].codePointAt(0) - right[i].codePointAt(0);
    if (diff !== 0) return diff;
  }
  return left.length - right.length;
}

/** `repr()` for the strings the runner interpolates into error messages. */
function pyRepr(value) {
  if (typeof value !== 'string') return String(value);
  let out = "'";
  for (const ch of value) {
    if (ch === '\\') out += '\\\\';
    else if (ch === "'") out += "\\'";
    else if (ch === '\n') out += '\\n';
    else if (ch === '\r') out += '\\r';
    else if (ch === '\t') out += '\\t';
    else if (ch.codePointAt(0) < 0x20 || ch.codePointAt(0) === 0x7f) {
      out += `\\x${ch.codePointAt(0).toString(16).padStart(2, '0')}`;
    } else out += ch;
  }
  return `${out}'`;
}

/** `str.splitlines()`: the nine line boundaries Python recognizes. */
function splitLines(text) {
  if (text === '') return [];
  const parts = text.split(/\r\n|[\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029]/);
  if (parts.length > 0 && parts[parts.length - 1] === '') parts.pop();
  return parts;
}

/** Python `json.dumps` string escaping (`ensure_ascii` toggles the \uXXXX form). */
function pyJsonString(text, ensureAscii) {
  let out = '"';
  for (const ch of text) {
    const code = ch.codePointAt(0);
    switch (ch) {
      case '"':
        out += '\\"';
        continue;
      case '\\':
        out += '\\\\';
        continue;
      case '\n':
        out += '\\n';
        continue;
      case '\r':
        out += '\\r';
        continue;
      case '\t':
        out += '\\t';
        continue;
      case '\b':
        out += '\\b';
        continue;
      case '\f':
        out += '\\f';
        continue;
      default:
        break;
    }
    if (code < 0x20) {
      out += `\\u${code.toString(16).padStart(4, '0')}`;
    } else if (ensureAscii && code > 0x7e) {
      if (code > 0xffff) {
        const offset = code - 0x10000;
        out += `\\u${(0xd800 + (offset >> 10)).toString(16).padStart(4, '0')}`;
        out += `\\u${(0xdc00 + (offset & 0x3ff)).toString(16).padStart(4, '0')}`;
      } else {
        out += `\\u${code.toString(16).padStart(4, '0')}`;
      }
    } else {
      out += ch;
    }
  }
  return `${out}"`;
}

/**
 * Python `json.dumps` with the options this runner uses. Python distinguishes
 * `int` from `float`; JavaScript does not, so an integral number is emitted in
 * the integer form (JSON bodies from PocketBase never carry `1.0`).
 */
function pyJsonDumps(value, options = {}) {
  const indent = options.indent ?? null;
  const sortKeys = options.sortKeys ?? false;
  const ensureAscii = options.ensureAscii ?? true;
  const separators = options.separators ?? null;
  const itemSeparator = indent === null ? (separators ? separators[0] : ', ') : ',';
  const keySeparator = indent === null && separators ? separators[1] : ': ';

  const encode = (node, level) => {
    if (node === null) return 'null';
    if (node === true) return 'true';
    if (node === false) return 'false';
    if (typeof node === 'number') {
      if (!Number.isFinite(node)) {
        // Python's default encoder writes NaN/Infinity (non-standard JSON).
        if (Number.isNaN(node)) return 'NaN';
        return node > 0 ? 'Infinity' : '-Infinity';
      }
      return String(node);
    }
    if (typeof node === 'string') return pyJsonString(node, ensureAscii);
    if (Array.isArray(node)) {
      if (node.length === 0) return '[]';
      const inner = indent === null ? null : '\n' + ' '.repeat(indent * (level + 1));
      const outer = indent === null ? null : '\n' + ' '.repeat(indent * level);
      const items = node.map((item) => encode(item, level + 1));
      if (indent === null) return `[${items.join(itemSeparator)}]`;
      return `[${inner}${items.join(itemSeparator + inner)}${outer}]`;
    }
    if (typeof node === 'object') {
      const keys = sortKeys ? Object.keys(node).sort(compareCodePoints) : Object.keys(node);
      if (keys.length === 0) return '{}';
      const inner = indent === null ? null : '\n' + ' '.repeat(indent * (level + 1));
      const outer = indent === null ? null : '\n' + ' '.repeat(indent * level);
      const items = keys.map(
        (key) => `${pyJsonString(key, ensureAscii)}${keySeparator}${encode(node[key], level + 1)}`,
      );
      if (indent === null) return `{${items.join(itemSeparator)}}`;
      return `{${inner}${items.join(itemSeparator + inner)}${outer}}`;
    }
    throw new TypeError(`Object of type ${typeof node} is not JSON serializable`);
  };

  return encode(value, 0);
}

/**
 * `bytes.decode("utf-8", errors="backslashreplace")`: valid sequences decode,
 * every byte that is not part of a valid sequence becomes `\xNN`. A leading BOM
 * is preserved (Python keeps it, `TextDecoder` would strip it).
 */
function decodeUtf8Backslashreplace(buffer) {
  let out = '';
  let index = 0;
  while (index < buffer.length) {
    const first = buffer[index];
    if (first < 0x80) {
      out += String.fromCharCode(first);
      index += 1;
      continue;
    }
    let size = 0;
    let code = 0;
    let minimum = 0;
    if ((first & 0xe0) === 0xc0) {
      size = 2;
      code = first & 0x1f;
      minimum = 0x80;
    } else if ((first & 0xf0) === 0xe0) {
      size = 3;
      code = first & 0x0f;
      minimum = 0x800;
    } else if ((first & 0xf8) === 0xf0) {
      size = 4;
      code = first & 0x07;
      minimum = 0x10000;
    }
    let valid = size > 0 && index + size <= buffer.length;
    if (valid) {
      for (let offset = 1; offset < size; offset += 1) {
        const next = buffer[index + offset];
        if ((next & 0xc0) !== 0x80) {
          valid = false;
          break;
        }
        code = (code << 6) | (next & 0x3f);
      }
      if (valid && (code < minimum || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff))) {
        valid = false;
      }
    }
    if (valid) {
      out += String.fromCodePoint(code);
      index += size;
    } else {
      out += `\\x${buffer[index].toString(16).padStart(2, '0')}`;
      index += 1;
    }
  }
  return out;
}

const STRICT_DECODER = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

/** Returns `[text, decodedOk]`, mirroring `_decode_body`. */
function decodeBody(buffer) {
  try {
    return [STRICT_DECODER.decode(buffer), true];
  } catch {
    return [decodeUtf8Backslashreplace(buffer), false];
  }
}

function expandUser(target) {
  if (target === '~') return os.homedir();
  if (target.startsWith('~/')) return path.join(os.homedir(), target.slice(2));
  return target;
}

/**
 * `Path(p).expanduser().resolve()`: absolute, normalized and with symlinks
 * resolved, even when trailing components do not exist yet (Python's
 * `strict=False` resolves the existing prefix).
 */
function resolveLikePython(target) {
  const expanded = expandUser(target);
  let current = path.resolve(expanded);
  const missing = [];
  for (;;) {
    try {
      const real = fs.realpathSync.native(current);
      return missing.length > 0 ? path.join(real, ...missing.reverse()) : real;
    } catch {
      const parent = path.dirname(current);
      if (parent === current) return path.resolve(expanded);
      missing.push(path.basename(current));
      current = parent;
    }
  }
}

function isPlainObject(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isFile(target) {
  try {
    return fs.statSync(target).isFile();
  } catch {
    return false;
  }
}

function isDir(target) {
  try {
    return fs.statSync(target).isDirectory();
  } catch {
    return false;
  }
}

function deepEqual(left, right) {
  if (left === right) return true;
  if (typeof left !== typeof right) return false;
  if (left === null || right === null) return false;
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right) || left.length !== right.length) return false;
    return left.every((item, index) => deepEqual(item, right[index]));
  }
  if (typeof left === 'object') {
    const leftKeys = Object.keys(left);
    const rightKeys = Object.keys(right);
    if (leftKeys.length !== rightKeys.length) return false;
    return leftKeys.every(
      (key) => Object.prototype.hasOwnProperty.call(right, key) && deepEqual(left[key], right[key]),
    );
  }
  return false;
}

// ---------------------------------------------------------------------------
// Errors and data model
// ---------------------------------------------------------------------------

/** Raised when a case file or the CLI arguments are invalid. */
class CaseError extends Error {
  constructor(message) {
    super(message);
    this.name = 'CaseError';
  }
}

/** Raised when a `${name}` placeholder cannot be resolved. */
class VariableError extends Error {
  constructor(message) {
    super(message);
    this.name = 'VariableError';
  }
}

/** One file part of a `multipart/form-data` request body. */
function multipartFile(field, filename, content, contentType = 'application/octet-stream') {
  return { field, filename, content, contentType };
}

/** A declarative `multipart/form-data` body. */
function multipart(fields, files, boundary = MULTIPART_BOUNDARY) {
  return { fields, files, boundary };
}

/**
 * A setup request executed once per server before a file's cases.
 * `pauseMs` is milliseconds to sleep before (or instead of) this fixture
 * request, used to wait for PocketBase's 3s batched log writer.
 */
function fixture(entry) {
  return { ...entry, pauseMs: getDefault(entry, 'pauseMs', 0) };
}

/** A normalized HTTP response. */
class Response {
  constructor(status, headers, body, error = null) {
    this.status = status;
    /** @type {Map<string, string[]>} lower-cased name -> values (wire order) */
    this.headers = headers;
    this.body = body;
    this.error = error;
  }

  header(name) {
    return this.headers.get(name.toLowerCase());
  }
}

/** Outcome of one case. */
class CaseResult {
  constructor({ case: testCase, reference, candidate, diffs, outcome, note = '', bodyDiff = null }) {
    this.case = testCase;
    this.reference = reference;
    this.candidate = candidate;
    this.diffs = diffs;
    this.outcome = outcome;
    this.note = note;
    this.bodyDiff = bodyDiff;
  }
}

class Difference {
  constructor(kind, message) {
    this.kind = kind;
    this.message = message;
  }
}

// ---------------------------------------------------------------------------
// Case loading
// ---------------------------------------------------------------------------

function loadJson(target) {
  let text;
  try {
    text = fs.readFileSync(target, 'utf8');
  } catch (error) {
    throw new CaseError(`cannot read case file ${target}: ${error.message}`);
  }
  try {
    return JSON.parse(text);
  } catch (error) {
    const { line, column } = jsonErrorPosition(text, error);
    throw new CaseError(
      `invalid JSON in case file ${target}: line ${line} column ${column}: ${error.message}`,
    );
  }
}

/** Best-effort line/column for a `JSON.parse` failure (Python reports both). */
function jsonErrorPosition(text, error) {
  const message = error.message;
  const located = /\(line (\d+) column (\d+)\)/.exec(message);
  if (located) return { line: Number(located[1]), column: Number(located[2]) };

  const atPosition = /at position (\d+)/.exec(message);
  if (atPosition) return positionOf(text, Number(atPosition[1]));

  // `Unexpected token 'X', ..."snippet" is not valid JSON`: V8 embeds the text
  // around the failure but no offset. Locate the snippet, then the offending
  // token inside it (it is the last occurrence, e.g. `{"cases": [}` -> `}`).
  const snippetMatch = /, (?:\.\.\.)?"([\s\S]*)" is not valid JSON$/.exec(message);
  if (snippetMatch) {
    const snippet = snippetMatch[1];
    const start = text.indexOf(snippet);
    const token = /^Unexpected token '(.)'/.exec(message);
    if (start !== -1) {
      const offset = token ? snippet.lastIndexOf(token[1]) : -1;
      return positionOf(text, start + (offset === -1 ? 0 : offset));
    }
  }
  return { line: 1, column: 1 };
}

/** 1-based line/column of a 0-based character offset. */
function positionOf(text, index) {
  const clamped = Math.max(0, Math.min(index, text.length));
  const before = text.slice(0, clamped);
  const lines = before.split('\n');
  return { line: lines.length, column: lines[lines.length - 1].length + 1 };
}

function asStrTuple(value, field, source) {
  if (value === null || value === undefined || !Array.isArray(value)) {
    throw new CaseError(`${source}: '${field}' must be a list of strings`);
  }
  return value.map((item) => {
    if (typeof item !== 'string' || item === '') {
      throw new CaseError(`${source}: '${field}' must contain non-empty strings`);
    }
    return item;
  });
}

function parseExtract(raw, source) {
  if (raw === null || raw === undefined) return {};
  if (!isPlainObject(raw)) throw new CaseError(`${source}: 'extract' must be an object`);
  const out = {};
  for (const [name, jsonPath] of Object.entries(raw)) {
    if (typeof name !== 'string' || name === '') {
      throw new CaseError(`${source}: 'extract' names must be non-empty strings`);
    }
    if (typeof jsonPath !== 'string' || jsonPath === '') {
      throw new CaseError(`${source}: 'extract.${name}' must be a JSON path string`);
    }
    out[name] = jsonPath;
  }
  return out;
}

function parseMultipart(raw, source) {
  if (raw === null || raw === undefined) return null;
  if (!isPlainObject(raw)) throw new CaseError(`${source}: 'multipart' must be an object`);

  const fieldsRaw = pyOr(raw.fields, {});
  if (!isPlainObject(fieldsRaw)) {
    throw new CaseError(`${source}: 'multipart.fields' must be an object`);
  }
  const fields = {};
  for (const [name, value] of Object.entries(fieldsRaw)) {
    if (typeof name !== 'string' || typeof value !== 'string') {
      throw new CaseError(`${source}: 'multipart.fields' must map strings to strings`);
    }
    fields[name] = value;
  }

  const filesRaw = pyOr(raw.files, []);
  if (!Array.isArray(filesRaw)) throw new CaseError(`${source}: 'multipart.files' must be a list`);
  const files = filesRaw.map((entry, index) => {
    const where = `${source}.files[${index}]`;
    if (!isPlainObject(entry)) throw new CaseError(`${where}: file part must be an object`);
    const { field, filename, content } = entry;
    const contentType = getDefault(entry, 'content_type', 'application/octet-stream');
    if (typeof field !== 'string' || field === '') {
      throw new CaseError(`${where}: 'field' is required`);
    }
    if (typeof filename !== 'string' || filename === '') {
      throw new CaseError(`${where}: 'filename' is required`);
    }
    if (typeof content !== 'string') {
      throw new CaseError(`${where}: 'content' must be a string`);
    }
    if (typeof contentType !== 'string' || contentType === '') {
      throw new CaseError(`${where}: 'content_type' must be a string`);
    }
    return multipartFile(field, filename, content, contentType);
  });

  if (Object.keys(fields).length === 0 && files.length === 0) {
    throw new CaseError(`${source}: 'multipart' needs fields and/or files`);
  }
  return multipart(fields, files);
}

function encodeMultipart(body, variables, where) {
  const { boundary } = body;
  const chunks = [];
  for (const [name, rawValue] of Object.entries(body.fields)) {
    const value = substitute(rawValue, variables, where);
    chunks.push(
      Buffer.from(
        `--${boundary}\r\n` +
          `Content-Disposition: form-data; name="${name}"\r\n\r\n` +
          `${value}\r\n`,
        'utf8',
      ),
    );
  }
  for (const part of body.files) {
    const filename = substitute(part.filename, variables, where);
    const content = substitute(part.content, variables, where);
    chunks.push(
      Buffer.from(
        `--${boundary}\r\n` +
          `Content-Disposition: form-data; name="${part.field}"; filename="${filename}"\r\n` +
          `Content-Type: ${part.contentType}\r\n\r\n` +
          `${content}\r\n`,
        'utf8',
      ),
    );
  }
  chunks.push(Buffer.from(`--${boundary}--\r\n`, 'utf8'));
  return Buffer.concat(chunks);
}

/** Replaces `${name}` placeholders in strings, recursively. */
function substitute(value, variables, where) {
  if (typeof value === 'string') {
    return value.replace(PLACEHOLDER_RE, (match, name) => {
      if (!Object.prototype.hasOwnProperty.call(variables, name)) {
        throw new VariableError(`undefined variable \${${name}} in ${where}`);
      }
      return variables[name];
    });
  }
  if (Array.isArray(value)) return value.map((item) => substitute(item, variables, where));
  if (isPlainObject(value)) {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = substitute(item, variables, where);
    return out;
  }
  return value;
}

/** Builds the request body after placeholder substitution. */
function buildRequestBody(spec, headers, variables) {
  const where = spec.name ?? 'case';
  const raw = spec.body;
  if (spec.multipart !== null && spec.multipart !== undefined) {
    if (raw !== null && raw !== undefined) {
      throw new VariableError(`${where}: 'body' and 'multipart' are mutually exclusive`);
    }
    const { boundary } = spec.multipart;
    if (!hasHeader(headers, 'content-type')) {
      headers['Content-Type'] = `multipart/form-data; boundary=${boundary}`;
    }
    return encodeMultipart(spec.multipart, variables, where);
  }

  if (raw === null || raw === undefined) return null;
  const substituted = substitute(raw, variables, where);
  if (typeof substituted === 'string') return Buffer.from(substituted, 'utf8');
  if (!hasHeader(headers, 'content-type')) headers['Content-Type'] = 'application/json';
  return Buffer.from(pyJsonDumps(substituted, { ensureAscii: false }), 'utf8');
}

function hasHeader(headers, name) {
  return Object.keys(headers).some((key) => key.toLowerCase() === name);
}

function parseXfail(raw, source) {
  if (raw === null || raw === undefined || raw === false) return null;
  if (raw === true) return { reason: 'known difference', expected_diff_kinds: null };
  if (!isPlainObject(raw)) throw new CaseError(`${source}: 'xfail' must be a bool or object`);

  const reason = raw.reason;
  if (typeof reason !== 'string' || pyStrip(reason) === '') {
    throw new CaseError(`${source}: 'xfail.reason' is required`);
  }
  let kinds = raw.expected_diff_kinds ?? null;
  if (kinds !== null) {
    if (!Array.isArray(kinds) || !kinds.every((item) => typeof item === 'string' && item !== '')) {
      throw new CaseError(`${source}: 'xfail.expected_diff_kinds' must be a list of strings`);
    }
    kinds = [...kinds];
  }
  return { reason: pyStrip(reason), expected_diff_kinds: kinds };
}

/** Validates the request fields shared by cases and fixtures. */
function requestParts(merged, where) {
  let method = merged.method;
  if (typeof method !== 'string' || pyStrip(method) === '') {
    throw new CaseError(`${where}: 'method' is required`);
  }
  method = pyStrip(method).toUpperCase();

  const target = merged.path;
  if (typeof target !== 'string' || !target.startsWith('/')) {
    throw new CaseError(`${where}: 'path' must start with '/'`);
  }

  const headersRaw = pyOr(merged.headers, {});
  if (!isPlainObject(headersRaw)) {
    throw new CaseError(`${where}: 'headers' must be an object`);
  }
  const headers = {};
  for (const [key, value] of Object.entries(headersRaw)) {
    if (typeof key !== 'string' || typeof value !== 'string') {
      throw new CaseError(`${where}: headers must map strings to strings`);
    }
    headers[key] = value;
  }

  const body = merged.body ?? null;
  if (body !== null && typeof body !== 'string' && !isPlainObject(body) && !Array.isArray(body)) {
    throw new CaseError(`${where}: 'body' must be a string, object or array`);
  }
  const multipartBody = parseMultipart(merged.multipart, where);
  if (body !== null && multipartBody !== null) {
    throw new CaseError(`${where}: 'body' and 'multipart' are mutually exclusive`);
  }

  return { method, path: target, headers, body, multipart: multipartBody };
}

function fixtureFromDict(entry, source, index, group) {
  let where = `${source} fixtures[${index}]`;
  if (!isPlainObject(entry)) throw new CaseError(`${where}: fixture must be an object`);

  const name = entry.name;
  if (typeof name !== 'string' || pyStrip(name) === '') {
    throw new CaseError(`${where}: 'name' is required`);
  }
  where = `${where} (${name})`;

  const pauseMs = getDefault(entry, 'pause_ms', 0);
  if (typeof pauseMs !== 'number' || !Number.isInteger(pauseMs) || pauseMs < 0) {
    throw new CaseError(`${where}: 'pause_ms' must be a non-negative integer`);
  }

  let parts;
  if (!Object.prototype.hasOwnProperty.call(entry, 'method') && !Object.prototype.hasOwnProperty.call(entry, 'path')) {
    if (pauseMs <= 0) {
      throw new CaseError(
        `${where}: a fixture needs 'method'/'path' or a positive 'pause_ms'`,
      );
    }
    parts = { method: '', path: '', headers: {}, body: null, multipart: null };
  } else {
    parts = requestParts(entry, where);
  }

  const expected = entry.expect_status ?? null;
  let expectStatus;
  if (expected === null) {
    expectStatus = Array.from({ length: 100 }, (_unused, offset) => 200 + offset);
  } else if (typeof expected === 'boolean') {
    throw new CaseError(`${where}: 'expect_status' must be an integer or list`);
  } else if (typeof expected === 'number' && Number.isInteger(expected)) {
    expectStatus = [expected];
  } else if (
    Array.isArray(expected) &&
    expected.every((item) => typeof item === 'number' && Number.isInteger(item))
  ) {
    expectStatus = [...expected];
  } else {
    throw new CaseError(`${where}: 'expect_status' must be an integer or list`);
  }

  return fixture({
    name: pyStrip(name),
    method: parts.method,
    path: parts.path,
    headers: parts.headers,
    body: parts.body,
    multipart: parts.multipart,
    expectStatus,
    extract: parseExtract(entry.extract, where),
    group,
    pauseMs,
  });
}

function caseFromDict(entry, source, index, defaults, fixtures, fixtureGroup) {
  let where = `${source}[${index}]`;
  if (!isPlainObject(entry)) throw new CaseError(`${where}: case must be an object`);

  const merged = { ...defaults, ...entry };

  const name = merged.name;
  if (typeof name !== 'string' || pyStrip(name) === '') {
    throw new CaseError(`${where}: 'name' is required`);
  }
  where = `${where} (${name})`;

  const parts = requestParts(merged, where);

  const expectedStatus = merged.expected_status ?? null;
  if (expectedStatus !== null && (typeof expectedStatus !== 'number' || !Number.isInteger(expectedStatus))) {
    throw new CaseError(`${where}: 'expected_status' must be an integer`);
  }

  let compareHeaders = DEFAULT_COMPARE_HEADERS;
  if (Object.prototype.hasOwnProperty.call(merged, 'compare_headers')) {
    compareHeaders = asStrTuple(merged.compare_headers, 'compare_headers', where).map((header) =>
      header.toLowerCase(),
    );
  }

  const compareBody = getDefault(merged, 'compare_body', 'auto');
  if (!JSON_BODY_MODES.includes(compareBody)) {
    throw new CaseError(
      `${where}: 'compare_body' must be one of ${JSON_BODY_MODES.join(', ')}`,
    );
  }

  let normalizeKeys = DEFAULT_NORMALIZE_KEYS;
  if (Object.prototype.hasOwnProperty.call(merged, 'normalize_keys')) {
    normalizeKeys = asStrTuple(merged.normalize_keys, 'normalize_keys', where);
  }

  let normalizers = DEFAULT_NORMALIZERS;
  if (Object.prototype.hasOwnProperty.call(merged, 'normalizers')) {
    normalizers = asStrTuple(merged.normalizers, 'normalizers', where);
  }

  const compareContentLength = getDefault(merged, 'compare_content_length', true);
  if (typeof compareContentLength !== 'boolean') {
    throw new CaseError(`${where}: 'compare_content_length' must be a boolean`);
  }

  let assertBodyContains = [];
  if (Object.prototype.hasOwnProperty.call(merged, 'assert_body_contains')) {
    assertBodyContains = asStrTuple(merged.assert_body_contains, 'assert_body_contains', where);
  }

  const xfail = parseXfail(merged.xfail, where);

  const golden = merged.golden ?? null;
  if (golden !== null && (typeof golden !== 'string' || golden === '')) {
    throw new CaseError(`${where}: 'golden' must be a file name`);
  }

  const description = getDefault(merged, 'description', '');
  if (typeof description !== 'string') {
    throw new CaseError(`${where}: 'description' must be a string`);
  }

  return {
    name: pyStrip(name),
    method: parts.method,
    path: parts.path,
    headers: parts.headers,
    body: parts.body,
    multipart: parts.multipart,
    expectedStatus,
    compareHeaders,
    compareBody,
    normalizeKeys,
    normalizers,
    compareContentLength,
    assertBodyContains,
    xfail,
    golden,
    description,
    source,
    fixtures,
    fixtureGroup,
    extract: parseExtract(merged.extract, where),
  };
}

/** Loads and validates all cases from `paths` (JSON files, in order). */
function loadCases(paths) {
  const cases = [];
  const seen = new Map();
  let groupCounter = 0;

  for (const target of paths) {
    const data = loadJson(target);
    let defaults;
    let rawCases;
    let rawFixtures;
    if (isPlainObject(data)) {
      defaults = pyOr(data.defaults, {});
      if (!isPlainObject(defaults)) {
        throw new CaseError(`${target}: 'defaults' must be an object`);
      }
      rawCases = data.cases ?? null;
      if (rawCases === null) throw new CaseError(`${target}: missing 'cases' list`);
      rawFixtures = pyOr(data.fixtures, []);
      if (!Array.isArray(rawFixtures)) {
        throw new CaseError(`${target}: 'fixtures' must be a list`);
      }
    } else {
      defaults = {};
      rawCases = data;
      rawFixtures = [];
    }

    if (!Array.isArray(rawCases)) throw new CaseError(`${target}: 'cases' must be a list`);

    let fixtureGroup;
    let fixtures;
    if (rawFixtures.length > 0) {
      fixtureGroup = groupCounter;
      groupCounter += 1;
      fixtures = rawFixtures.map((entry, index) =>
        fixtureFromDict(entry, String(target), index, fixtureGroup),
      );
    } else {
      fixtureGroup = -1;
      fixtures = [];
    }

    rawCases.forEach((entry, index) => {
      const testCase = caseFromDict(entry, String(target), index, defaults, fixtures, fixtureGroup);
      if (seen.has(testCase.name)) {
        throw new CaseError(
          `duplicate case name ${pyRepr(testCase.name)} in ${seen.get(testCase.name)} and ${target}`,
        );
      }
      seen.set(testCase.name, String(target));
      cases.push(testCase);
    });
  }

  if (cases.length === 0) {
    throw new CaseError(
      `no cases found (looked at: ${paths.map((target) => String(target)).join(', ') || '<none>'})`,
    );
  }
  return cases;
}

function discoverCaseFiles(casesDir) {
  if (!isDir(casesDir)) throw new CaseError(`cases directory not found: ${casesDir}`);
  // Python's `glob("*.json")` does not match dotfiles.
  const paths = fs
    .readdirSync(casesDir)
    .filter((name) => !name.startsWith('.') && name.endsWith('.json'))
    .map((name) => path.join(casesDir, name))
    .sort(compareCodePoints);
  if (paths.length === 0) throw new CaseError(`no *.json case files in ${casesDir}`);
  return paths;
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/** Lower-cases header names and preserves repeated values (wire order). */
function canonicalHeaders(rawHeaders) {
  const headers = new Map();
  for (let index = 0; index + 1 < rawHeaders.length; index += 2) {
    const name = rawHeaders[index].toLowerCase();
    const values = headers.get(name);
    if (values === undefined) headers.set(name, [rawHeaders[index + 1]]);
    else values.push(rawHeaders[index + 1]);
  }
  return headers;
}

/** Splits `scheme://authority/path?query#fragment` without re-encoding it. */
function splitUrl(urlString) {
  const match = /^([A-Za-z][A-Za-z0-9+.-]*):\/\/([^/?#]*)(.*)$/.exec(urlString);
  if (match === null) throw new Error(`invalid URL: ${urlString}`);
  const scheme = match[1].toLowerCase();
  const authority = match[2];
  let rest = match[3];
  const hash = rest.indexOf('#');
  if (hash !== -1) rest = rest.slice(0, hash); // urllib strips the fragment
  if (rest === '') rest = '/';

  const hostMatch = /^(\[[^\]]*\]|[^:]*)(?::(\d*))?$/.exec(authority);
  const hostname = hostMatch ? hostMatch[1].replace(/^\[|\]$/g, '') : authority;
  const port = hostMatch && hostMatch[2] ? Number(hostMatch[2]) : scheme === 'https' ? 443 : 80;
  return { scheme, hostname, port, target: rest };
}

function timeoutError(timeoutMs) {
  const error = new Error(`timed out after ${timeoutMs / 1000}s`);
  error.name = 'TimeoutError';
  return error;
}

/**
 * Executes one request and resolves with a `Response`; a transport failure
 * becomes `status 0` plus `error` text (as in Python).
 */
function requestOnce(urlString, method, headers, body, timeoutMs) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (response) => {
      if (settled) return;
      settled = true;
      resolve(response);
    };

    let target;
    try {
      target = splitUrl(urlString);
    } catch (error) {
      finish(new Response(0, new Map(), Buffer.alloc(0), `${error.name}: ${error.message}`));
      return;
    }

    const sendHeaders = {
      // urllib opens a fresh connection per request and asks for identity;
      // keeping both makes the observed request equivalent.
      Connection: 'close',
      'Accept-Encoding': 'identity',
      'User-Agent': COMPAT_USER_AGENT,
      ...headers,
    };
    if (body !== null) {
      // Explicit length: without it Node would chunk (and skip the body on
      // DELETE/GET), while http.client always sends Content-Length.
      sendHeaders['Content-Length'] = String(body.length);
      if (!hasHeader(headers, 'content-type')) {
        // urllib's default for a body without an explicit content type.
        sendHeaders['Content-Type'] = 'application/x-www-form-urlencoded';
      }
    }

    const transport = target.scheme === 'https' ? https : http;
    const request = transport.request(
      {
        hostname: target.hostname,
        port: target.port,
        path: target.target,
        method,
        headers: sendHeaders,
        agent: false,
        timeout: timeoutMs,
      },
      (response) => {
        const chunks = [];
        response.on('data', (chunk) => chunks.push(chunk));
        response.on('error', (error) => finish(errorResponse(error)));
        response.on('end', () => {
          finish(
            new Response(
              response.statusCode ?? 0,
              canonicalHeaders(response.rawHeaders),
              method === 'HEAD' ? Buffer.alloc(0) : Buffer.concat(chunks),
            ),
          );
        });
      },
    );

    // Python's socket timeout covers connect(); Node's `timeout` option only
    // starts once the socket is connected, so bound the handshake explicitly.
    const connectTimer = setTimeout(() => request.destroy(timeoutError(timeoutMs)), timeoutMs);
    const clearConnectTimer = () => clearTimeout(connectTimer);
    request.on('socket', (socket) => {
      socket.once('connect', clearConnectTimer);
      socket.once('secureConnect', clearConnectTimer);
    });
    request.on('response', clearConnectTimer);
    request.on('timeout', () => request.destroy(timeoutError(timeoutMs)));
    request.on('error', (error) => {
      clearConnectTimer();
      finish(errorResponse(error));
    });
    request.on('close', clearConnectTimer);
    request.end(body === null ? undefined : body);
  });
}

function errorResponse(error) {
  return new Response(
    0,
    new Map(),
    Buffer.alloc(0),
    `${error.name || 'Error'}: ${error.message}`,
  );
}

/** Executes one case/fixture; transport and variable errors become `error`. */
async function performRequest(baseUrl, spec, timeout, variables) {
  const where = spec.name ?? 'case';
  let targetPath;
  let headers;
  let body;
  try {
    targetPath = substitute(spec.path, variables, where);
    headers = {};
    for (const [name, value] of Object.entries(spec.headers)) {
      headers[name] = substitute(value, variables, where);
    }
    body = buildRequestBody(spec, headers, variables);
  } catch (error) {
    if (error instanceof VariableError) {
      return new Response(0, new Map(), Buffer.alloc(0), error.message);
    }
    throw error;
  }

  const url = baseUrl.replace(/\/+$/, '') + targetPath;
  return requestOnce(url, spec.method, headers, body, Math.round(timeout * 1000));
}

// ---------------------------------------------------------------------------
// Normalization
// ---------------------------------------------------------------------------

function replaceVolatileKeys(value, keys) {
  if (Array.isArray(value)) return value.map((item) => replaceVolatileKeys(item, keys));
  if (isPlainObject(value)) {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      out[key] = keys.includes(key) && item !== null ? VOLATILE_SENTINEL : replaceVolatileKeys(item, keys);
    }
    return out;
  }
  return value;
}

function transformStrings(value, transform) {
  if (Array.isArray(value)) return value.map((item) => transformStrings(item, transform));
  if (isPlainObject(value)) {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = transformStrings(item, transform);
    return out;
  }
  if (typeof value === 'string') return transform(value);
  return value;
}

function dropKeys(value, keys) {
  if (Array.isArray(value)) return value.map((item) => dropKeys(item, keys));
  if (isPlainObject(value)) {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      if (!keys.includes(key)) out[key] = dropKeys(item, keys);
    }
    return out;
  }
  return value;
}

function maskIds(value) {
  return ID_RE.test(value) ? '<id>' : value;
}

function maskTimestamps(value) {
  return TIMESTAMP_RE.test(value) ? '<timestamp>' : value;
}

function maskJwt(value) {
  return JWT_RE.test(value) ? '<jwt>' : value;
}

/**
 * Masks the per-call OAuth2 PKCE values embedded in provider URLs.
 *
 * `GET /auth-methods` returns a fresh `state`, `codeVerifier` and
 * `codeChallenge` on every call, and the generated `authURL` repeats the state
 * and challenge in its query string. Removing them keeps the redirect envelope
 * comparable without discarding the URL shape itself.
 */
function maskOAuth2(value) {
  return value
    .replace(/\bstate=[A-Za-z0-9]+/g, 'state=<state>')
    .replace(/\bcode_challenge=[A-Za-z0-9_-]+/g, 'code_challenge=<challenge>')
    .replace(/\bcode_verifier=[A-Za-z0-9_-]+/g, 'code_verifier=<verifier>');
}

function maskCollectionIds(value) {
  return COLLECTION_ID_RE.test(value) ? '<collection>' : value;
}

function maskTempViewNames(value) {
  return TEMP_VIEW_RE.test(value) ? '<temp-view>' : value;
}

function maskFileNames(value) {
  return FILE_NAME_RE.test(value) ? '<file>' : value;
}

function maskEmbeddedFileNames(value) {
  return value.replace(FILE_NAME_TOKEN_RE, '<file>');
}

function maskBackupPaths(value) {
  return value.replace(BACKUP_PATH_RE, '<data>/backups/');
}

function maskUploadSuffix(value) {
  return value.replace(UPLOAD_SUFFIX_RE, '_<random>');
}

/**
 * Collapses the modal verb in Go 1.27's `encoding/json/v2` error prefix.
 *
 * Go deliberately randomizes the wording once per process: `SemanticError.Error`
 * prefixes its message with `errorModalVerb()`, a `sync.OnceValue` that returns
 * whichever of `"cannot"` / `"unable to"` the runtime's two-entry map iteration
 * reaches first (`$GOROOT/src/encoding/json/v2/errors.go`, "Hyrum-proof" the
 * message). Both renderings are the same error for the same payload, so only
 * that prefix verb is masked; the type, JSON pointer and underlying message
 * stay exact and are still compared.
 */
function maskGoJSONModalVerb(value) {
  return value.replace(/\bjson: (?:cannot|unable to) (?=unmarshal|marshal)/g, 'json: <modal> ');
}

function applyNormalizer(value, spec) {
  const separator = spec.indexOf(':');
  const name = separator === -1 ? spec : spec.slice(0, separator);
  const argument = separator === -1 ? '' : spec.slice(separator + 1);

  if (name === 'drop_keys') {
    const keys = argument
      .split(',')
      .map((part) => pyStrip(part))
      .filter((part) => part !== '');
    if (keys.length === 0) {
      throw new CaseError(`normalizer ${pyRepr(spec)} needs keys, e.g. drop_keys:a,b`);
    }
    return dropKeys(value, keys);
  }
  if (name === 'mask_ids') return transformStrings(value, maskIds);
  if (name === 'mask_timestamps') return transformStrings(value, maskTimestamps);
  if (name === 'mask_jwt') return transformStrings(value, maskJwt);
  if (name === 'mask_oauth2') return transformStrings(value, maskOAuth2);
  if (name === 'mask_collection_ids') return transformStrings(value, maskCollectionIds);
  if (name === 'mask_temp_view_names') return transformStrings(value, maskTempViewNames);

  if (name === 'mask_file_names') return transformStrings(value, maskFileNames);
  if (name === 'mask_embedded_file_names') return transformStrings(value, maskEmbeddedFileNames);
  if (name === 'mask_backup_paths') return transformStrings(value, maskBackupPaths);
  if (name === 'mask_upload_suffix') return transformStrings(value, maskUploadSuffix);
  if (name === 'mask_go_json_modal_verb') return transformStrings(value, maskGoJSONModalVerb);
  throw new CaseError(`unknown normalizer ${pyRepr(spec)}`);
}

/** Applies key and string normalizers to a parsed JSON body. */
function normalizeBody(value, testCase) {
  let normalized = replaceVolatileKeys(value, testCase.normalizeKeys);
  for (const spec of testCase.normalizers) normalized = applyNormalizer(normalized, spec);
  return normalized;
}

function normalizeHeaderValue(name, values) {
  if (values === undefined || values === null || values.length === 0) return null;
  if (VOLATILE_HEADERS.includes(name)) return ['<volatile>'];
  if (name === 'vary') {
    const parts = new Set();
    for (const value of values) {
      for (const part of value.split(',')) {
        const stripped = pyStrip(part);
        if (stripped !== '') parts.add(stripped.toLowerCase());
      }
    }
    return Array.from(parts).sort(compareCodePoints);
  }
  if (name === 'content-disposition') {
    // Uploaded file names carry a per-server random suffix; the disposition
    // type (inline/attachment) is still compared.
    return values.map((value) => value.replace(DISPOSITION_FILENAME_RE, 'filename="<volatile>"'));
  }
  return [...values];
}

function formatHeaderValue(value) {
  if (value === null) return '<absent>';
  return value.join(', ');
}

function headerEquals(left, right) {
  if (left === null || right === null) return left === right;
  if (left.length !== right.length) return false;
  return left.every((item, index) => item === right[index]);
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

/** Returns `[kind, value]` where kind is json/text/empty/invalid-json. */
function parseBody(response, mode) {
  if (response.body.length === 0) return ['empty', null];
  const [text] = decodeBody(response.body);
  const stripped = pyLstrip(text);
  const first = stripped === '' ? '' : String.fromCodePoint(stripped.codePointAt(0));
  if (mode === 'json' || (mode === 'auto' && (first === '{' || first === '['))) {
    try {
      return ['json', JSON.parse(text)];
    } catch {
      return ['invalid-json', text];
    }
  }
  return ['text', text];
}

function short(value, limit = 70) {
  const text = pyJsonDumps(value, { ensureAscii: false, sortKeys: true });
  if (Array.from(text).length > limit) return `${Array.from(text).slice(0, limit - 3).join('')}...`;
  return text;
}

/** Portable `type(x)` tag: int and float are indistinguishable in JavaScript. */
function jsonType(value) {
  if (value === null) return 'NoneType';
  if (Array.isArray(value)) return 'list';
  if (typeof value === 'boolean') return 'bool';
  if (typeof value === 'number') return 'number';
  if (typeof value === 'string') return 'str';
  if (isPlainObject(value)) return 'dict';
  return typeof value;
}

/** Returns a JSON-path style description of the first mismatch. */
function firstJsonDifference(oracle, ferrobase, jsonPath = '$') {
  if (jsonType(oracle) !== jsonType(ferrobase)) {
    return `${jsonPath}: oracle=${short(oracle)} ferrobase=${short(ferrobase)}`;
  }
  if (isPlainObject(oracle)) {
    const oracleKeys = Object.keys(oracle).sort(compareCodePoints);
    const ferrobaseKeys = Object.keys(ferrobase).sort(compareCodePoints);
    const missing = oracleKeys.filter((key) => !ferrobaseKeys.includes(key));
    const extra = ferrobaseKeys.filter((key) => !oracleKeys.includes(key));
    if (missing.length > 0 || extra.length > 0) {
      const parts = [];
      if (missing.length > 0) parts.push(`missing in ferrobase: ${missing.join(', ')}`);
      if (extra.length > 0) parts.push(`extra in ferrobase: ${extra.join(', ')}`);
      return `${jsonPath}: ${parts.join('; ')}`;
    }
    for (const key of oracleKeys) {
      const diff = firstJsonDifference(oracle[key], ferrobase[key], `${jsonPath}.${key}`);
      if (diff) return diff;
    }
    return null;
  }
  if (Array.isArray(oracle)) {
    if (oracle.length !== ferrobase.length) {
      return `${jsonPath}: oracle length=${oracle.length} ferrobase length=${ferrobase.length}`;
    }
    for (let index = 0; index < oracle.length; index += 1) {
      const diff = firstJsonDifference(oracle[index], ferrobase[index], `${jsonPath}[${index}]`);
      if (diff) return diff;
    }
    return null;
  }
  if (!deepEqual(oracle, ferrobase)) {
    return `${jsonPath}: oracle=${short(oracle)} ferrobase=${short(ferrobase)}`;
  }
  return null;
}

function canonicalBody(kind, value) {
  if (kind === 'json') return pyJsonDumps(value, { indent: 2, sortKeys: true, ensureAscii: false });
  if (kind === 'empty') return '';
  return String(value);
}

// --- difflib.SequenceMatcher port (autojunk included) -----------------------

class SequenceMatcher {
  constructor(a, b, autojunk = true) {
    this.a = a;
    this.b = b;
    this.autojunk = autojunk;
    this.chainB();
  }

  chainB() {
    const b = this.b;
    const b2j = new Map();
    b.forEach((element, index) => {
      const indices = b2j.get(element);
      if (indices === undefined) b2j.set(element, [index]);
      else indices.push(index);
    });

    this.bjunk = new Set();
    this.bpopular = new Set();
    if (this.autojunk && b.length >= 200) {
      // Python: ntest = n // 100 + 1; popular when it occurs more than ntest times.
      const ntest = Math.floor(b.length / 100) + 1;
      for (const [element, indices] of b2j) {
        if (indices.length > ntest) this.bpopular.add(element);
      }
      for (const element of this.bpopular) b2j.delete(element);
    }
    this.b2j = b2j;
  }

  findLongestMatch(alo = 0, ahi = this.a.length, blo = 0, bhi = this.b.length) {
    const a = this.a;
    const b = this.b;
    const b2j = this.b2j;
    const isbjunk = (element) => this.bjunk.has(element);
    let besti = alo;
    let bestj = blo;
    let bestsize = 0;
    let j2len = new Map();
    const nothing = [];

    for (let i = alo; i < ahi; i += 1) {
      const newj2len = new Map();
      for (const j of b2j.get(a[i]) ?? nothing) {
        if (j < blo) continue;
        if (j >= bhi) break;
        const k = (j2len.get(j - 1) ?? 0) + 1;
        newj2len.set(j, k);
        if (k > bestsize) {
          besti = i - k + 1;
          bestj = j - k + 1;
          bestsize = k;
        }
      }
      j2len = newj2len;
    }

    // Extend the best by non-junk elements on each end.
    while (besti > alo && bestj > blo && !isbjunk(b[bestj - 1]) && a[besti - 1] === b[bestj - 1]) {
      besti -= 1;
      bestj -= 1;
      bestsize += 1;
    }
    while (
      besti + bestsize < ahi &&
      bestj + bestsize < bhi &&
      !isbjunk(b[bestj + bestsize]) &&
      a[besti + bestsize] === b[bestj + bestsize]
    ) {
      bestsize += 1;
    }

    // Matching junk on each side of it is sucked up too.
    while (besti > alo && bestj > blo && isbjunk(b[bestj - 1]) && a[besti - 1] === b[bestj - 1]) {
      besti -= 1;
      bestj -= 1;
      bestsize += 1;
    }
    while (
      besti + bestsize < ahi &&
      bestj + bestsize < bhi &&
      isbjunk(b[bestj + bestsize]) &&
      a[besti + bestsize] === b[bestj + bestsize]
    ) {
      bestsize += 1;
    }

    return [besti, bestj, bestsize];
  }

  getMatchingBlocks() {
    if (this.matchingBlocks) return this.matchingBlocks;
    const la = this.a.length;
    const lb = this.b.length;
    const queue = [[0, la, 0, lb]];
    const matchingBlocks = [];

    while (queue.length > 0) {
      const [alo, ahi, blo, bhi] = queue.pop();
      const [i, j, k] = this.findLongestMatch(alo, ahi, blo, bhi);
      if (k > 0) {
        matchingBlocks.push([i, j, k]);
        if (alo < i && blo < j) queue.push([alo, i, blo, j]);
        if (i + k < ahi && j + k < bhi) queue.push([i + k, ahi, j + k, bhi]);
      }
    }
    matchingBlocks.sort((left, right) => left[0] - right[0] || left[1] - right[1]);

    // Collapse adjacent blocks.
    let i1 = 0;
    let j1 = 0;
    let k1 = 0;
    const nonAdjacent = [];
    for (const [i2, j2, k2] of matchingBlocks) {
      if (i1 + k1 === i2 && j1 + k1 === j2) {
        k1 += k2;
      } else {
        if (k1 > 0) nonAdjacent.push([i1, j1, k1]);
        i1 = i2;
        j1 = j2;
        k1 = k2;
      }
    }
    if (k1 > 0) nonAdjacent.push([i1, j1, k1]);
    nonAdjacent.push([la, lb, 0]);
    this.matchingBlocks = nonAdjacent;
    return nonAdjacent;
  }

  getOpcodes() {
    if (this.opcodes) return this.opcodes;
    let i = 0;
    let j = 0;
    const answer = [];
    for (const [ai, bj, size] of this.getMatchingBlocks()) {
      let tag = '';
      if (i < ai && j < bj) tag = 'replace';
      else if (i < ai) tag = 'delete';
      else if (j < bj) tag = 'insert';
      if (tag) answer.push([tag, i, ai, j, bj]);
      i = ai + size;
      j = bj + size;
      if (size) answer.push(['equal', ai, i, bj, j]);
    }
    this.opcodes = answer;
    return answer;
  }

  getGroupedOpcodes(n = 3) {
    let codes = this.getOpcodes();
    if (codes.length === 0) codes = [['equal', 0, 1, 0, 1]];
    else codes = codes.map((code) => [...code]);

    if (codes[0][0] === 'equal') {
      const [tag, i1, i2, j1, j2] = codes[0];
      codes[0] = [tag, Math.max(i1, i2 - n), i2, Math.max(j1, j2 - n), j2];
    }
    if (codes[codes.length - 1][0] === 'equal') {
      const index = codes.length - 1;
      const [tag, i1, i2, j1, j2] = codes[index];
      codes[index] = [tag, i1, Math.min(i2, i1 + n), j1, Math.min(j2, j1 + n)];
    }

    const nn = n + n;
    const groups = [];
    let group = [];
    for (const code of codes) {
      let [tag, i1, i2, j1, j2] = code;
      if (tag === 'equal' && i2 - i1 > nn) {
        group.push([tag, i1, Math.min(i2, i1 + n), j1, Math.min(j2, j1 + n)]);
        groups.push(group);
        group = [];
        i1 = Math.max(i1, i2 - n);
        j1 = Math.max(j1, j2 - n);
      }
      group.push([code[0], i1, i2, j1, j2]);
    }
    if (group.length > 0 && !(group.length === 1 && group[0][0] === 'equal')) groups.push(group);
    return groups;
  }
}

function formatRangeUnified(start, stop) {
  let beginning = start + 1;
  const length = stop - start;
  if (length === 1) return `${beginning}`;
  if (length === 0) beginning -= 1;
  return `${beginning},${length}`;
}

/** `difflib.unified_diff(..., lineterm="")` as a single string. */
function unifiedDiff(a, b, fromfile, tofile, n = 3) {
  const lines = [];
  let started = false;
  for (const group of new SequenceMatcher(a, b).getGroupedOpcodes(n)) {
    if (!started) {
      started = true;
      lines.push(`--- ${fromfile}`);
      lines.push(`+++ ${tofile}`);
    }
    const first = group[0];
    const last = group[group.length - 1];
    lines.push(`@@ -${formatRangeUnified(first[1], last[2])} +${formatRangeUnified(first[3], last[4])} @@`);
    for (const [tag, i1, i2, j1, j2] of group) {
      if (tag === 'equal') {
        for (const line of a.slice(i1, i2)) lines.push(` ${line}`);
        continue;
      }
      if (tag === 'replace' || tag === 'delete') {
        for (const line of a.slice(i1, i2)) lines.push(`-${line}`);
      }
      if (tag === 'replace' || tag === 'insert') {
        for (const line of b.slice(j1, j2)) lines.push(`+${line}`);
      }
    }
  }
  return lines.join('\n');
}

function bodyUnifiedDiff(oracleKind, oracle, rustKind, rust) {
  return unifiedDiff(
    splitLines(canonicalBody(oracleKind, oracle)),
    splitLines(canonicalBody(rustKind, rust)),
    'oracle',
    'ferrobase',
  );
}

/**
 * Whether a response body contains `needle`.
 *
 * The raw bytes are checked first (covers text bodies and unescaped JSON), then
 * every string value of the parsed JSON (covers message text whose JSON
 * encoding escapes quotes).
 */
function bodyContains(response, needle) {
  if (response.body.length === 0) return false;
  const [text] = decodeBody(response.body);
  if (text.includes(needle)) return true;
  const [kind, parsed] = parseBody(response, 'auto');
  return kind === 'json' && jsonStringContains(parsed, needle);
}

function jsonStringContains(value, needle) {
  if (typeof value === 'string') return value.includes(needle);
  if (Array.isArray(value)) return value.some((item) => jsonStringContains(item, needle));
  if (isPlainObject(value)) return Object.values(value).some((item) => jsonStringContains(item, needle));
  return false;
}

/** Compares oracle/reference and Ferrobase responses for one case. */
function compareResponses(testCase, reference, candidate) {
  const diffs = [];

  if (testCase.expectedStatus !== null && reference.status !== testCase.expectedStatus) {
    diffs.push(
      new Difference(
        'oracle',
        `expected status ${testCase.expectedStatus}, oracle returned ${reference.status} (oracle drift?)`,
      ),
    );
  }

  if (reference.status !== candidate.status) {
    diffs.push(
      new Difference(
        'status',
        `oracle=${reference.status || 'ERR'} ferrobase=${candidate.status || 'ERR'}`,
      ),
    );
  }

  for (const name of testCase.compareHeaders) {
    const expected = normalizeHeaderValue(name, reference.header(name));
    const actual = normalizeHeaderValue(name, candidate.header(name));
    if (!headerEquals(expected, actual)) {
      diffs.push(
        new Difference(
          `header:${name}`,
          `oracle=${formatHeaderValue(expected)} ferrobase=${formatHeaderValue(actual)}`,
        ),
      );
    }
  }

  // Content-Length is only meaningful when both sides actually sent a body.
  if (
    testCase.compareContentLength &&
    !testCase.compareHeaders.includes('content-length') &&
    testCase.method !== 'HEAD' &&
    reference.body.length > 0 &&
    candidate.body.length > 0
  ) {
    const expected = normalizeHeaderValue('content-length', reference.header('content-length'));
    const actual = normalizeHeaderValue('content-length', candidate.header('content-length'));
    if (!headerEquals(expected, actual)) {
      diffs.push(
        new Difference(
          'header:content-length',
          `oracle=${formatHeaderValue(expected)} ferrobase=${formatHeaderValue(actual)}`,
        ),
      );
    }
  }

  // Case-level semantic assertions that stay exact even when a normalizer
  // masks a documented nondeterministic fragment elsewhere in the message.
  for (const needle of testCase.assertBodyContains) {
    if (!bodyContains(reference, needle)) {
      diffs.push(
        new Difference('body', `oracle body is missing required substring ${pyRepr(needle)}`),
      );
    }
    if (!bodyContains(candidate, needle)) {
      diffs.push(
        new Difference('body', `ferrobase body is missing required substring ${pyRepr(needle)}`),
      );
    }
  }

  let bodyDiff = null;
  if (testCase.compareBody !== 'none') {
    let [oracleKind, oracleValue] = parseBody(reference, testCase.compareBody);
    let [rustKind, rustValue] = parseBody(candidate, testCase.compareBody);

    if (oracleKind === 'json') oracleValue = normalizeBody(oracleValue, testCase);
    if (rustKind === 'json') rustValue = normalizeBody(rustValue, testCase);

    if (oracleKind !== rustKind) {
      diffs.push(new Difference('body', `oracle kind=${oracleKind} ferrobase kind=${rustKind}`));
      bodyDiff = bodyUnifiedDiff(oracleKind, oracleValue, rustKind, rustValue);
    } else if (oracleKind === 'json') {
      const first = firstJsonDifference(oracleValue, rustValue);
      if (first) {
        diffs.push(new Difference('body', first));
        bodyDiff = bodyUnifiedDiff(oracleKind, oracleValue, rustKind, rustValue);
      }
    } else if (!deepEqual(oracleValue, rustValue)) {
      diffs.push(new Difference('body', 'text bodies differ'));
      bodyDiff = bodyUnifiedDiff(oracleKind, oracleValue, rustKind, rustValue);
    }
  }

  return { diffs, bodyDiff };
}

// ---------------------------------------------------------------------------
// Fixtures and variable extraction
// ---------------------------------------------------------------------------

/** Resolves a dotted JSON path (`record.id`, `items.0.id`). */
function jsonPathGet(value, jsonPath) {
  let current = value;
  for (const part of jsonPath.split('.')) {
    if (isPlainObject(current)) {
      if (!Object.prototype.hasOwnProperty.call(current, part)) return MISSING;
      current = current[part];
    } else if (Array.isArray(current)) {
      if (!/^[+-]?\d+$/.test(pyStrip(part))) return MISSING;
      const index = Number.parseInt(pyStrip(part), 10);
      if (index < 0 || index >= current.length) return MISSING;
      current = current[index];
    } else {
      return MISSING;
    }
  }
  return current;
}

/** Stores values from a JSON response into `variables`; returns an error text. */
function extractVariables(response, extract, variables, where) {
  if (Object.keys(extract).length === 0) return null;
  const [kind, parsed] = parseBody(response, 'json');
  if (kind !== 'json') {
    return `${where}: cannot extract variables, response is ${kind} (not JSON)`;
  }
  for (const [name, jsonPath] of Object.entries(extract)) {
    const found = jsonPathGet(parsed, jsonPath);
    if (found === MISSING) {
      return `${where}: cannot extract ${pyRepr(name)}: no value at ${pyRepr(jsonPath)}`;
    }
    if (found === null) {
      return `${where}: cannot extract ${pyRepr(name)}: value at ${pyRepr(jsonPath)} is null`;
    }
    if (isPlainObject(found) || Array.isArray(found)) {
      variables[name] = pyJsonDumps(found, { sortKeys: true });
    } else {
      variables[name] = String(found);
    }
  }
  return null;
}

/** Runs a file's fixture group once per server and caches its variables. */
class FixtureRunner {
  constructor(timeout) {
    this.timeout = timeout;
    this.cache = new Map();
  }

  async run(fixtures, group, baseUrl, builtins) {
    const key = `${baseUrl}\u0000${group}`;
    const cached = this.cache.get(key);
    if (cached !== undefined) return cached;

    const variables = { ...builtins };
    let error = null;
    for (const step of fixtures) {
      if (step.pauseMs > 0) await sleep(step.pauseMs);
      if (!step.method) {
        // Sleep-only fixture (e.g. waiting for the batched log writer).
        continue;
      }
      const response = await performRequest(baseUrl, step, this.timeout, variables);
      if (response.error) {
        error = `fixture ${pyRepr(step.name)} failed: ${response.error}`;
        break;
      }
      if (!step.expectStatus.includes(response.status)) {
        const [bodyText] = decodeBody(response.body);
        error =
          `fixture ${pyRepr(step.name)}: expected status ` +
          `${step.expectStatus.join(' or ')}, got ${response.status} ` +
          `(body: ${pyRepr(truncateCodePoints(bodyText, 300))})`;
        break;
      }
      const extractError = extractVariables(
        response,
        step.extract,
        variables,
        `fixture ${pyRepr(step.name)}`,
      );
      if (extractError) {
        error = extractError;
        break;
      }
    }

    const result = { variables, error };
    this.cache.set(key, result);
    return result;
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** `text[:limit]` by code point (Python slices strings by code point). */
function truncateCodePoints(text, limit) {
  const points = Array.from(text);
  return points.length > limit ? points.slice(0, limit).join('') : text;
}

// ---------------------------------------------------------------------------
// Golden files
// ---------------------------------------------------------------------------

function goldenFileName(testCase) {
  if (testCase.golden) return testCase.golden;
  return `${testCase.name.toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '')}.json`;
}

function goldenPath(directory, testCase) {
  return path.join(directory, goldenFileName(testCase));
}

/**
 * Records the live Go oracle responses as golden files. Returns
 * `[exitStatus, captured]`; `captured` maps case names to the oracle response
 * used for the golden file, so a following comparison run does not replay the
 * stateful fixtures twice.
 */
async function captureGoldens(cases, goBase, directory, timeout, oracleLabel, builtins = null, responses = null) {
  fs.mkdirSync(directory, { recursive: true });
  const fixtures = new FixtureRunner(timeout);
  const variables = { ...(builtins ?? {}) };
  let failures = 0;

  for (const testCase of cases) {
    const { variables: fixtureVars, error: fixtureError } = await fixtures.run(
      testCase.fixtures,
      testCase.fixtureGroup,
      goBase,
      builtins ?? {},
    );
    if (fixtureError) {
      writeErr(`error: could not capture ${testCase.name}: ${fixtureError}`);
      for (const [name, value] of Object.entries(fixtureVars)) {
        if (!Object.prototype.hasOwnProperty.call(variables, name)) variables[name] = value;
      }
      failures += 1;
      continue;
    }
    Object.assign(variables, fixtureVars);

    const response = await performRequest(goBase, testCase, timeout, variables);
    const target = goldenPath(directory, testCase);
    if (response.error) {
      writeErr(`error: could not capture ${testCase.name}: ${response.error}`);
      failures += 1;
      continue;
    }
    const extractError = extractVariables(
      response,
      testCase.extract,
      variables,
      `case ${pyRepr(testCase.name)}`,
    );
    if (extractError) {
      writeErr(`error: could not capture ${testCase.name}: ${extractError}`);
      failures += 1;
      continue;
    }

    if (responses !== null) responses.set(testCase.name, response);

    const [text] = decodeBody(response.body);
    const headers = {};
    for (const name of Array.from(response.headers.keys()).sort(compareCodePoints)) {
      if (VOLATILE_HEADERS.includes(name) || TRANSPORT_HEADERS.includes(name)) continue;
      headers[name] = response.headers.get(name);
    }
    const capturedAt = new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');
    const record = {
      schema: 1,
      case: testCase.name,
      description: testCase.description,
      request: {
        method: testCase.method,
        path: testCase.path,
        headers: testCase.headers,
      },
      response: {
        status: response.status,
        headers,
        body_text: text,
      },
      captured_at: capturedAt,
      oracle_label: oracleLabel,
      // Part of the checked-in golden content; update it only when the
      // harness itself changes.
      generated_by: 'tests/compat/diff-api.mjs --capture-golden',
    };

    // Keep the file (and its captured_at) stable when only the timestamp would
    // change.
    if (isFile(target)) {
      let previous = null;
      try {
        previous = JSON.parse(fs.readFileSync(target, 'utf8'));
      } catch {
        previous = null;
      }
      if (
        isPlainObject(previous) &&
        deepEqual(previous.request, record.request) &&
        deepEqual(previous.response, record.response) &&
        deepEqual(previous.description, record.description) &&
        previous.oracle_label === record.oracle_label
      ) {
        writeOut(`unchanged ${testCase.name} -> ${target}`);
        continue;
      }
    }

    fs.writeFileSync(target, `${pyJsonDumps(record, { indent: 2, sortKeys: true })}\n`, 'utf8');
    writeOut(`captured ${testCase.name} -> ${target}`);
  }

  const captured = responses ?? new Map();
  if (failures > 0) {
    writeErr(`error: ${failures} golden capture(s) failed`);
    return [1, captured];
  }
  writeOut(`captured ${cases.length} golden response(s) in ${directory}`);
  return [0, captured];
}

/** Loads a golden file as a reference response. */
function loadGolden(target, testCase) {
  const data = loadJson(target);
  try {
    const response = data.response;
    const status = pyInt(response.status);
    const rawHeaders = pyOr(response.headers, {});
    const headers = new Map();
    for (const [name, values] of Object.entries(rawHeaders)) {
      if (typeof values === 'string') headers.set(name.toLowerCase(), [values]);
      else if (Array.isArray(values)) headers.set(name.toLowerCase(), values.map((value) => String(value)));
      else throw new TypeError(`header ${pyRepr(name)} has an invalid value`);
    }
    const bodyText = getDefault(response, 'body_text', '');
    if (typeof bodyText !== 'string') {
      throw new TypeError("'response.body_text' must be a string");
    }
    return new Response(status, headers, Buffer.from(bodyText, 'utf8'));
  } catch (error) {
    if (error instanceof CaseError) throw error;
    const message =
      error instanceof TypeError && error.message.startsWith('header')
        ? error.message
        : error.message;
    throw new CaseError(
      `${target}: invalid golden file for case ${testCase.name}: ${message}`,
    );
  }
}

/** Python `int(value)`: accepts integral numbers and integer strings. */
function pyInt(value) {
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) throw new TypeError('cannot convert float to integer');
    return Math.trunc(value);
  }
  if (typeof value === 'boolean') return value ? 1 : 0;
  if (typeof value === 'string') {
    const text = pyStrip(value);
    if (!/^[+-]?\d+$/.test(text)) {
      throw new TypeError(`invalid literal for int() with base 10: ${pyRepr(value)}`);
    }
    return Number.parseInt(text, 10);
  }
  if (value === null || value === undefined) {
    throw new TypeError("int() argument must be a string or a number, not 'NoneType'");
  }
  throw new TypeError(`int() argument must be a string or a number, not '${jsonType(value)}'`);
}

// ---------------------------------------------------------------------------
// Runner and reporting
// ---------------------------------------------------------------------------

function evaluate(testCase, reference, candidate, diffs, allowXpass) {
  if (reference.error) {
    return new CaseResult({
      case: testCase,
      reference,
      candidate,
      diffs,
      outcome: 'FAIL',
      note: `oracle request failed: ${reference.error}`,
    });
  }
  if (candidate.error) {
    return new CaseResult({
      case: testCase,
      reference,
      candidate,
      diffs,
      outcome: 'FAIL',
      note: `Ferrobase request failed: ${candidate.error}`,
    });
  }

  if (diffs.length === 0) {
    if (testCase.xfail) {
      let outcome = 'XPASS';
      let note =
        'unexpected pass: Ferrobase now matches the oracle; ' +
        'remove the xfail marker for this case';
      if (allowXpass) {
        outcome = 'XFAIL';
        note = 'xfail marker is stale (allowed by --allow-xpass)';
      }
      return new CaseResult({ case: testCase, reference, candidate, diffs, outcome, note });
    }
    return new CaseResult({ case: testCase, reference, candidate, diffs, outcome: 'PASS' });
  }

  if (testCase.xfail) {
    const allowed = testCase.xfail.expected_diff_kinds;
    if (allowed && allowed.length > 0) {
      const unexpected = diffs.filter((diff) => !allowed.includes(diff.kind));
      if (unexpected.length > 0) {
        return new CaseResult({
          case: testCase,
          reference,
          candidate,
          diffs,
          outcome: 'FAIL',
          note: `xfail expected only ${allowed.join(', ')}; unexpected difference: ${unexpected[0].kind}`,
        });
      }
    }
    return new CaseResult({ case: testCase, reference, candidate, diffs, outcome: 'XFAIL' });
  }

  return new CaseResult({ case: testCase, reference, candidate, diffs, outcome: 'FAIL' });
}

function statusColumn(result) {
  const reference = result.reference.error ? 'ERR' : String(result.reference.status);
  const candidate = result.candidate.error ? 'ERR' : String(result.candidate.status);
  return `${reference}/${candidate}`;
}

function firstDiff(result) {
  if (result.note) return result.note;
  if (result.diffs.length === 0) return '-';
  const diff = result.diffs[0];
  const text = `${diff.kind}: ${diff.message}`;
  const points = Array.from(text);
  if (points.length > 96) return `${points.slice(0, 93).join('')}...`;
  return text;
}

/** `"{:<w}"` for Python's format mini-language, by code point like Python. */
function padEnd(text, width) {
  const points = Array.from(text);
  if (points.length >= width) return text;
  return text + ' '.repeat(width - points.length);
}

function printTable(results, verbose) {
  writeOut('');
  writeOut(`${padEnd('RESULT', 7)} ${padEnd('CASE', 32)} ${padEnd('ORACLE/RUST', 11)} FIRST DIFF`);
  writeOut(`${padEnd('-'.repeat(7), 7)} ${padEnd('-'.repeat(32), 32)} ${padEnd('-'.repeat(11), 11)} ${'-'.repeat(10)}`);
  for (const result of results) {
    writeOut(
      `${padEnd(result.outcome, 7)} ${padEnd(result.case.name, 32)} ${padEnd(statusColumn(result), 11)} ${firstDiff(result)}`,
    );
  }

  const detailed = results.filter(
    (result) =>
      result.outcome === 'FAIL' ||
      result.outcome === 'XPASS' ||
      (verbose && result.outcome === 'XFAIL'),
  );
  for (const result of detailed) {
    writeOut('');
    writeOut(`--- ${result.case.name} (${result.outcome}) ---`);
    if (result.case.description) writeOut(`    ${result.case.description}`);
    let requestLine = `    ${result.case.method} ${result.case.path}`;
    const headerNames = Object.keys(result.case.headers);
    if (headerNames.length > 0) {
      const rendered = headerNames
        .sort(compareCodePoints)
        .map((key) => `${key}=${result.case.headers[key]}`)
        .join(', ');
      requestLine += ` (headers: ${rendered})`;
    }
    writeOut(requestLine);
    if (result.note) writeOut(`    note: ${result.note}`);
    for (const diff of result.diffs) writeOut(`    - ${diff.kind}: ${diff.message}`);
    if (result.bodyDiff) {
      writeOut('');
      for (const line of splitLines(result.bodyDiff)) writeOut(`    ${line}`);
    }
  }

  const known = results.filter((result) => result.outcome === 'XFAIL');
  if (known.length > 0) {
    writeOut('');
    writeOut('Known differences (xfail):');
    for (const result of known) {
      writeOut(`  ${result.case.name}: ${result.case.xfail.reason}`);
      const kinds = result.case.xfail.expected_diff_kinds;
      if (kinds && kinds.length > 0) {
        writeOut(`    expected diff kinds: ${kinds.join(', ')}`);
      }
    }
  }
}

function summarize(results) {
  const counts = new Map();
  for (const result of results) {
    counts.set(result.outcome, (counts.get(result.outcome) ?? 0) + 1);
  }

  const failed = (counts.get('FAIL') ?? 0) + (counts.get('XPASS') ?? 0);
  const skipped = counts.get('SKIP') ?? 0;
  writeOut('');
  writeOut(
    `${results.length} case(s): ${counts.get('PASS') ?? 0} passed, ${failed} failed, ` +
      `${counts.get('XFAIL') ?? 0} xfail, ${skipped} skipped`,
  );
  return failed > 0 ? 1 : 0;
}

async function run(args) {
  let casePaths;
  if (args.caseFile) {
    casePaths = args.caseFile.map((target) => resolveLikePython(target));
  } else {
    casePaths = discoverCaseFiles(resolveLikePython(args.cases));
  }

  let cases = loadCases(casePaths);
  if (args.only) {
    cases = cases.filter((testCase) => args.only.some((selector) => testCase.name.includes(selector)));
    if (cases.length === 0) {
      throw new CaseError(`no case matched --only ${args.only.join(', ')}`);
    }
  }

  const builtins = {
    su_email: args.superuserEmail,
    su_password: args.superuserPassword,
  };

  // Cases that configure an OAuth2 provider point its endpoints at a local fake
  // provider (`${oauth2_base}`), so the differential suite never touches the
  // public network. The fake provider only starts when a loaded case needs it.
  let fakeOAuth2 = null;
  if (cases.some((testCase) => JSON.stringify(testCase).includes('oauth2_base'))) {
    fakeOAuth2 = await startFakeOAuth2Provider();
    builtins.oauth2_base = fakeOAuth2.baseUrl;
  }
  try {
    return await runWithBuiltins(args, cases, builtins);
  } finally {
    if (fakeOAuth2) await fakeOAuth2.close();
  }
}

async function runWithBuiltins(args, cases, builtins) {

  let captured = new Map();
  if (args.captureGolden) {
    const directory = resolveLikePython(args.captureGolden);
    const [status, capturedResponses] = await captureGoldens(
      cases,
      args.go,
      directory,
      args.timeout,
      args.oracleLabel,
      builtins,
      captured,
    );
    captured = capturedResponses;
    if (status !== 0 || args.captureOnly) return status;
  }

  const referenceMode = args.golden ? 'golden' : 'oracle';
  const goldenDir = args.golden ? resolveLikePython(args.golden) : null;

  const fixtures = new FixtureRunner(args.timeout);
  const oracleVars = { ...builtins };
  const rustVars = { ...builtins };

  const sideRequest = async (testCase, baseUrl, variables) => {
    const { variables: fixtureVars, error: fixtureError } = await fixtures.run(
      testCase.fixtures,
      testCase.fixtureGroup,
      baseUrl,
      builtins,
    );
    if (fixtureError) return new Response(0, new Map(), Buffer.alloc(0), fixtureError);
    Object.assign(variables, fixtureVars);
    const response = await performRequest(baseUrl, testCase, args.timeout, variables);
    if (response.error) return response;
    const extractError = extractVariables(
      response,
      testCase.extract,
      variables,
      `case ${pyRepr(testCase.name)}`,
    );
    if (extractError) {
      return new Response(response.status, response.headers, response.body, extractError);
    }
    return response;
  };

  const results = [];
  for (const testCase of cases) {
    let reference;
    if (referenceMode === 'golden') {
      const target = goldenPath(goldenDir, testCase);
      if (!isFile(target)) {
        results.push(
          new CaseResult({
            case: testCase,
            reference: new Response(0, new Map(), Buffer.alloc(0)),
            candidate: new Response(0, new Map(), Buffer.alloc(0)),
            diffs: [],
            outcome: 'SKIP',
            note: `no golden file at ${target}`,
          }),
        );
        continue;
      }
      reference = loadGolden(target, testCase);
      const extractError = extractVariables(
        reference,
        testCase.extract,
        oracleVars,
        `golden for ${pyRepr(testCase.name)}`,
      );
      if (extractError) {
        reference = new Response(reference.status, reference.headers, reference.body, extractError);
      }
    } else if (captured.has(testCase.name)) {
      // Reuse the response captured moments ago instead of replaying the
      // fixtures (stateful setups may not be idempotent).
      reference = captured.get(testCase.name);
    } else {
      reference = await sideRequest(testCase, args.go, oracleVars);
    }

    const candidate = await sideRequest(testCase, args.rust, rustVars);
    const { diffs, bodyDiff } = compareResponses(testCase, reference, candidate);
    const result = evaluate(testCase, reference, candidate, diffs, args.allowXpass);
    if (result.diffs.length > 0) result.bodyDiff = bodyDiff;
    results.push(result);
  }

  printTable(results, args.verbose);
  return summarize(results);
}

// ---------------------------------------------------------------------------
// CLI (argparse-compatible surface)
// ---------------------------------------------------------------------------

const PROG = path.basename(process.argv[1] ?? 'diff-api.mjs');

const OPTIONS = [
  {
    name: '--go',
    metavar: 'URL',
    takesValue: true,
    help: 'base URL of the live Go PocketBase oracle',
  },
  {
    name: '--golden',
    metavar: 'DIR',
    takesValue: true,
    optionalValue: true,
    help:
      'compare Ferrobase against captured golden files instead of a live ' +
      'oracle (default: tests/compat/golden)',
  },
  {
    name: '--rust',
    metavar: 'URL',
    takesValue: true,
    required: true,
    help: 'base URL of the Ferrobase server',
  },
  {
    name: '--cases',
    metavar: 'DIR',
    takesValue: true,
    help: 'directory with *.json case files (default: tests/compat/cases)',
  },
  {
    name: '--case-file',
    metavar: 'FILE',
    takesValue: true,
    help: 'load this case file instead of --cases (repeatable)',
  },
  {
    name: '--capture-golden',
    metavar: 'DIR',
    takesValue: true,
    optionalValue: true,
    help: 'capture the live oracle responses into golden files (default: tests/compat/golden)',
  },
  {
    name: '--capture-only',
    takesValue: false,
    help: 'capture goldens and exit without running the comparison',
  },
  {
    name: '--oracle-label',
    metavar: 'ORACLE_LABEL',
    takesValue: true,
    help: 'label stored in captured golden files',
  },
  {
    name: '--superuser-email',
    metavar: 'SUPERUSER_EMAIL',
    takesValue: true,
    help:
      'superuser email seeded by tools/compat/oracle.mjs and exposed to ' +
      'fixtures as ${su_email} (default: compat@example.com)',
  },
  {
    name: '--superuser-password',
    metavar: 'SUPERUSER_PASSWORD',
    takesValue: true,
    help:
      'superuser password seeded by tools/compat/oracle.mjs and exposed to ' +
      'fixtures as ${su_password} (default: compat-pass-123)',
  },
  {
    name: '--only',
    metavar: 'SUBSTR',
    takesValue: true,
    help: 'run only cases whose name contains SUBSTR (repeatable)',
  },
  {
    name: '--timeout',
    metavar: 'SECONDS',
    takesValue: true,
    help: 'per-request timeout (default: 5)',
  },
  {
    name: '--verbose',
    takesValue: false,
    help: 'print unified body diffs and details for xfail cases',
  },
  {
    name: '--allow-xpass',
    takesValue: false,
    help: 'do not fail when an xfail case unexpectedly passes',
  },
];

const LONG_OPTIONS = ['--help', ...OPTIONS.map((option) => option.name)];
const MAX_HELP_POSITION = 24;
const USAGE_WIDTH = 80;

function optionInvocation(option) {
  return option.metavar ? `${option.name} ${option.metavar}` : option.name;
}

// argparse renders the usage block for both --help and argument errors.
const USAGE_TEXT = [
  `usage: ${PROG} [-h] (--go URL | --golden [DIR]) --rust URL [--cases DIR]`,
  '                    [--case-file FILE] [--capture-golden [DIR]]',
  '                    [--capture-only] [--oracle-label ORACLE_LABEL]',
  '                    [--superuser-email SUPERUSER_EMAIL]',
  '                    [--superuser-password SUPERUSER_PASSWORD]',
  '                    [--only SUBSTR] [--timeout SECONDS] [--verbose]',
  '                    [--allow-xpass]',
].join('\n');

function helpText() {

  const invocations = ['-h, --help', ...OPTIONS.map(optionInvocation)];
  const actionMaxLength = Math.max(...invocations.map((invocation) => invocation.length));
  const helpPosition = Math.min(actionMaxLength + 2, MAX_HELP_POSITION);
  const actionWidth = helpPosition - 2;

  const entries = [['-h, --help', 'show this help message and exit']];
  for (const option of OPTIONS) {
    entries.push([optionInvocation(option), option.help]);
  }
  const body = entries
    .map(([invocation, help]) => {
      if (invocation.length <= actionWidth) {
        return `  ${invocation}${' '.repeat(actionWidth - invocation.length)}  ${help}`;
      }
      return `  ${invocation}\n${' '.repeat(helpPosition)}${help}`;
    })
    .join('\n');

  return [
    USAGE_TEXT,
    '',
    'Differential contract runner: replay HTTP cases against the Go PocketBase',
    'oracle and the Rust Ferrobase server, then diff status, selected headers and',
    'JSON bodies.',
    '',
    'optional arguments:',
    body,
    '',
    `Example: node tests/compat/diff-api.mjs --go http://127.0.0.1:18090 --rust http://127.0.0.1:19091`,
    '',
  ].join('\n');
}

function argumentError(message) {
  writeErr(USAGE_TEXT);
  writeErr(`${PROG}: error: ${message}`);
  process.exit(2);
}

function matchLongOption(name) {
  if (LONG_OPTIONS.includes(name)) return name;
  const candidates = LONG_OPTIONS.filter((option) => option.startsWith(name));
  if (candidates.length > 1) {
    argumentError(`ambiguous option: ${name} could match ${candidates.join(', ')}`);
  }
  return candidates[0] ?? null;
}

function pyFloat(text, optionName) {
  const trimmed = pyStrip(text);
  if (!/^[+-]?(?:inf(?:inity)?|nan)$/i.test(trimmed) && !/^[+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i.test(trimmed)) {
    argumentError(`argument ${optionName}: invalid float value: ${pyRepr(text)}`);
  }
  const lowered = trimmed.toLowerCase();
  if (lowered.includes('nan')) return Number.NaN;
  if (lowered.includes('inf')) return lowered.startsWith('-') ? -Infinity : Infinity;
  return Number(trimmed);
}

function parseArgs(argv) {
  const args = {
    go: null,
    golden: null,
    rust: null,
    cases: DEFAULT_CASES_DIR,
    caseFile: null,
    captureGolden: null,
    captureOnly: false,
    oracleLabel: 'PocketBase Go oracle',
    superuserEmail: 'compat@example.com',
    superuserPassword: 'compat-pass-123',
    only: null,
    timeout: 5.0,
    verbose: false,
    allowXpass: false,
  };
  const extras = [];
  const seen = [];
  let optionsEnded = false;

  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (optionsEnded) {
      extras.push(arg);
      continue;
    }
    if (arg === '--') {
      optionsEnded = true;
      continue;
    }
    if (arg === '-h' || arg === '--help') {
      writeOut(helpText());
      process.exit(0);
    }
    if (!arg.startsWith('--') || arg === '-') {
      // Short options (`-h` handled above) and positionals are unrecognised.
      extras.push(arg);
      continue;
    }

    const equals = arg.indexOf('=');
    const name = equals === -1 ? arg : arg.slice(0, equals);
    const inlineValue = equals === -1 ? undefined : arg.slice(equals + 1);
    const resolved = matchLongOption(name);
    if (resolved === null) {
      extras.push(arg);
      continue;
    }
    if (resolved === '--help') {
      writeOut(helpText());
      process.exit(0);
    }

    const option = OPTIONS.find((candidate) => candidate.name === resolved);
    seen.push(option.name);
    let value = inlineValue;
    if (option.takesValue) {
      if (value === undefined) {
        const next = argv[index + 1];
        if (next !== undefined && !(next !== '-' && next.startsWith('-') && next !== '-')) {
          value = next;
          index += 1;
        } else if (option.optionalValue) {
          value = DEFAULT_GOLDEN_DIR;
        } else {
          argumentError(`argument ${option.name}: expected one argument`);
        }
      }
      if (option.name === '--timeout') {
        args.timeout = pyFloat(value, option.name);
        continue;
      }
      if (option.name === '--go') args.go = value;
      else if (option.name === '--golden') args.golden = value;
      else if (option.name === '--rust') args.rust = value;
      else if (option.name === '--cases') args.cases = value;
      else if (option.name === '--case-file') (args.caseFile ??= []).push(value);
      else if (option.name === '--capture-golden') args.captureGolden = value;
      else if (option.name === '--oracle-label') args.oracleLabel = value;
      else if (option.name === '--superuser-email') args.superuserEmail = value;
      else if (option.name === '--superuser-password') args.superuserPassword = value;
      else if (option.name === '--only') (args.only ??= []).push(value);
      continue;
    }

    if (inlineValue !== undefined) {
      argumentError(`argument ${option.name}: ignored explicit argument ${pyRepr(inlineValue)}`);
    }
    if (option.name === '--capture-only') args.captureOnly = true;
    else if (option.name === '--verbose') args.verbose = true;
    else if (option.name === '--allow-xpass') args.allowXpass = true;
  }

  if (extras.length > 0) {
    argumentError(`unrecognized arguments: ${extras.join(' ')}`);
  }

  // argparse: mutually exclusive required group, then the required --rust.
  const sourceOptions = seen.filter((name) => name === '--go' || name === '--golden');
  if (new Set(sourceOptions).size > 1) {
    argumentError(`argument ${sourceOptions[1]}: not allowed with argument ${sourceOptions[0]}`);
  }
  if (sourceOptions.length === 0) {
    argumentError('one of the arguments --go --golden is required');
  }
  if (!seen.includes('--rust')) {
    argumentError('the following arguments are required: --rust');
  }

  return args;
}

function writeOut(text) {
  process.stdout.write(text === '' ? '\n' : `${text}\n`);
}

function writeErr(text) {
  process.stderr.write(`${text}\n`);
}

async function main(argv) {
  const args = parseArgs(argv);

  if (args.captureOnly && !args.captureGolden) {
    argumentError('--capture-only requires --capture-golden');
  }
  if (args.captureGolden && !args.go) {
    argumentError('--capture-golden requires --go (a live oracle)');
  }
  if (args.timeout <= 0) {
    argumentError('--timeout must be greater than zero');
  }
  if (!args.superuserEmail || !args.superuserPassword) {
    argumentError('--superuser-email and --superuser-password must not be empty');
  }

  try {
    return await run(args);
  } catch (error) {
    if (error instanceof CaseError) {
      writeErr(`error: ${error.message}`);
      return 2;
    }
    throw error;
  }
}

process.on('SIGINT', () => {
  writeErr('interrupted');
  process.exit(130);
});

try {
  process.exitCode = await main(process.argv.slice(2));
} catch (error) {
  writeErr(`${error?.stack ?? String(error)}`);
  process.exitCode = 1;
}