#!/usr/bin/env node
/**
 * Generate the Rust dependency license bundle for Ferrobase.
 *
 * The report and its messages are produced by this tool; `--check` rebuilds the
 * report in memory and compares it against the committed copy byte for byte.
 *
 * The report is derived from `Cargo.lock` through `cargo metadata` and from the
 * license files shipped in each crate's unpacked source directory, so it has no
 * network or tooling dependency beyond a Rust toolchain. It is deterministic:
 * no timestamps, no absolute paths, and every table is sorted explicitly.
 *
 * Usage:
 *     node tools/gen-rust-licenses.mjs            # write docs/RUST_DEPENDENCIES.md
 *     node tools/gen-rust-licenses.mjs --check    # verify the committed copy
 *     node tools/gen-rust-licenses.mjs --quiet    # silence success output
 *
 * `--check --strict-revision` also fails when the advisory `Source revision` row
 * is stale (i.e. a full byte-for-byte comparison).
 *
 * Exit status:
 *     0  report written, or the committed report matches and the policy passes
 *     1  license policy failure, drift in `--check` mode, or a tooling error
 *
 * Policy summary: permissive licenses only (MIT, Apache-2.0, BSD-2/3-Clause,
 * ISC, Zlib, 0BSD, Unicode-3.0/DFS, CC0-1.0, MIT-0, CDLA-Permissive-2.0,
 * BSL-1.0, Unlicense, Apache-2.0 WITH LLVM-exception). An `OR` expression is
 * accepted when one branch is allowed; an `AND` expression needs every branch.
 * GPL/AGPL/SSPL/CPAL/OSL/EPL-only expressions and crates without license
 * metadata fail the check.
 *
 * `--check` compares byte for byte, except for the single `Source revision` row
 * in the provenance table. That row records `git rev-parse HEAD`, and committing
 * the report necessarily moves HEAD, so a self-referential row can never be
 * self-consistent; ignoring it lets the check gate releases instead of failing
 * on every tag. The `Cargo.lock` SHA-256 and all package rows are compared
 * strictly.
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.dirname(
  path.dirname(fs.realpathSync(fileURLToPath(import.meta.url))),
);
const DEFAULT_OUTPUT = path.join(ROOT, "docs", "RUST_DEPENDENCIES.md");

// Top-level license-ish files inside an unpacked crate source directory.
const TEXT_PATTERNS = ["LICENSE*", "LICENCE*", "COPYING*", "NOTICE*", "UNLICENSE*"];

// Refuse to inline more than this from one file. Real license texts are far
// smaller; the cap only guards against a crate that mislabels a blob as LICENSE.
const MAX_TEXT_CHARS = 32_000;
const MAX_FILE_BYTES = 512 * 1024;
const SOFT_SIZE_WARN_BYTES = 1_900_000;

const ALLOWED_LICENSES = new Set([
  "0BSD",
  "Apache-2.0",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "BSL-1.0",
  "CC0-1.0",
  "CDLA-Permissive-2.0",
  "ISC",
  "MIT",
  "MIT-0",
  "Unicode-3.0",
  "Unicode-DFS-2016", // pre-3.0 SPDX name for the same Unicode license
  "Unlicense",
  "Zlib",
]);

const ALLOWED_WITH_EXCEPTIONS = new Set(["Apache-2.0 WITH LLVM-exception"]);

// Copyleft families called out explicitly by the policy.
const DENIED_FAMILY_RE = /^(?:A?GPL|LGPL|SSPL|CPAL|OSL|EPL)-/;

const TOKEN_RE = /\s*(?:(AND|OR|WITH)\b|(\/)|(\()|(\))|([A-Za-z0-9][A-Za-z0-9.+\-]*))/y;

const REVISION_ROW_RE = /^\| Source revision\b.*$/gm;

// ---------------------------------------------------------------------------
// Small Python-compatibility helpers
// ---------------------------------------------------------------------------

// Python's `str.isspace` set, minus nothing: `\s` in JavaScript also matches
// U+FEFF (which Python does not) and misses U+001C..U+001F (which Python
// treats as whitespace), so the set is spelled out explicitly.
const PY_WS = "\\t\\n\\v\\f\\r\\x1c-\\x1f \\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const PY_STRIP_RE = new RegExp(`^[${PY_WS}]+|[${PY_WS}]+$`, "gu");
const PY_RSTRIP_RE = new RegExp(`[${PY_WS}]+$`, "u");
const PY_LSTRIP_RE = new RegExp(`^[${PY_WS}]+`, "u");

function pyStrip(value) {
  return value.replace(PY_LSTRIP_RE, "").replace(PY_RSTRIP_RE, "");
}

function pyRstrip(value) {
  return value.replace(PY_RSTRIP_RE, "");
}

function pyStripNewlines(value) {
  return value.replace(/^\n+/, "").replace(/\n+$/, "");
}

/** Python `str.rstrip("\n")`: only newline characters, only on the right. */
function pyRstripNewlines(value) {
  return value.replace(/\n+$/, "");
}

/** Python string ordering compares code points, not UTF-16 code units. */
function cmpStr(a, b) {
  if (a === b) return 0;
  const ai = Array.from(a);
  const bi = Array.from(b);
  const limit = Math.min(ai.length, bi.length);
  for (let index = 0; index < limit; index += 1) {
    const left = ai[index].codePointAt(0);
    const right = bi[index].codePointAt(0);
    if (left !== right) return left - right;
  }
  return ai.length - bi.length;
}

/** Python `bytes.strip()` (ASCII whitespace) is empty for blank raw files. */
function bytesAreBlank(buffer) {
  for (const byte of buffer) {
    if (byte !== 0x20 && byte !== 0x09 && byte !== 0x0a && byte !== 0x0b && byte !== 0x0c && byte !== 0x0d) {
      return false;
    }
  }
  return true;
}

/** Python `repr()` for the strings this script can put into an error message. */
function pyRepr(value) {
  let out = "'";
  for (const char of value) {
    if (char === "'") out += "\\'";
    else if (char === "\\") out += "\\\\";
    else if (char === "\n") out += "\\n";
    else if (char === "\r") out += "\\r";
    else if (char === "\t") out += "\\t";
    else out += char;
  }
  return `${out}'`;
}

/** Python `str.splitlines()`: split on every Unicode line boundary. */
function pySplitLines(text) {
  if (text === "") return [];
  const parts = text.split(/(\r\n|[\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029])/);
  const lines = [];
  for (let index = 0; index < parts.length; index += 2) {
    lines.push(parts[index]);
  }
  const endsWithBreak = /(\r\n|[\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029])$/.test(text);
  if (endsWithBreak && lines.length > 0 && lines[lines.length - 1] === "") {
    lines.pop();
  }
  return lines;
}

function pyListLength(value) {
  let count = 0;
  for (const _char of value) count += 1;
  return count;
}

function pyListSlice(value, start, stop) {
  return Array.from(value).slice(start, stop).join("");
}

function sha256Hex(data) {
  return createHash("sha256").update(data).digest("hex");
}

function statOrNull(target) {
  try {
    return fs.statSync(target);
  } catch {
    return null;
  }
}

function isFile(target) {
  const stat = statOrNull(target);
  return stat !== null && stat.isFile();
}

function makeDirRecursive(target) {
  fs.mkdirSync(target, { recursive: true });
}

// ---------------------------------------------------------------------------
// License expression parsing and policy evaluation
// ---------------------------------------------------------------------------

class ExpressionError extends Error {}

function versionKey(version) {
  /** Sort key that orders `0.9.1` before `0.10.0` instead of after it. */
  const parts = [];
  for (const chunk of version.split(/[.+-]/)) {
    // Python's `str.isdigit()`; Cargo versions are ASCII in practice.
    if (chunk.length > 0 && /^[0-9]+$/.test(chunk)) {
      parts.push([0, Number.parseInt(chunk, 10), ""]);
    } else {
      parts.push([1, 0, chunk]);
    }
  }
  return parts;
}

function cmpVersionKey(a, b) {
  const limit = Math.min(a.length, b.length);
  for (let index = 0; index < limit; index += 1) {
    const left = a[index];
    const right = b[index];
    const order =
      left[0] - right[0] ||
      left[1] - right[1] ||
      cmpStr(left[2], right[2]);
    if (order !== 0) return order;
  }
  return a.length - b.length;
}

function tokenize(expression) {
  const tokens = [];
  const text = pyStrip(expression);
  let pos = 0;
  while (pos < text.length) {
    TOKEN_RE.lastIndex = pos;
    const match = TOKEN_RE.exec(text);
    if (!match) {
      throw new ExpressionError(`unexpected input at ${pyRepr(text.slice(pos))}`);
    }
    const [, operator, slash, openParen, closeParen, ident] = match;
    if (operator) tokens.push(operator);
    else if (slash) tokens.push("/");
    else if (openParen) tokens.push("(");
    else if (closeParen) tokens.push(")");
    else if (ident) tokens.push(ident);
    else throw new ExpressionError(`cannot tokenize ${pyRepr(text.slice(pos))}`);
    pos = TOKEN_RE.lastIndex;
  }
  if (tokens.length === 0) {
    throw new ExpressionError("empty license expression");
  }
  return tokens;
}

/**
 * Recursive descent parser for `AND`/`OR`/`WITH` expressions.
 *
 * The legacy crates.io slash form (`MIT/Apache-2.0`) is treated as `OR`,
 * which is what dual-licensing with that spelling has always meant.
 */
class Parser {
  constructor(tokens) {
    this.tokens = tokens;
    this.pos = 0;
  }

  peek() {
    if (this.pos >= this.tokens.length) return null;
    return this.tokens[this.pos];
  }

  take() {
    const token = this.peek();
    if (token !== null) this.pos += 1;
    return token;
  }

  parse() {
    const node = this.expression();
    if (this.peek() !== null) {
      throw new ExpressionError(`unexpected token ${pyRepr(this.peek())}`);
    }
    return node;
  }

  expression() {
    const branches = [this.conjunction()];
    while (this.peek() === "OR" || this.peek() === "/") {
      this.take();
      branches.push(this.conjunction());
    }
    return branches.length === 1 ? branches[0] : { kind: "or", branches };
  }

  conjunction() {
    const branches = [this.term()];
    while (this.peek() === "AND") {
      this.take();
      branches.push(this.term());
    }
    return branches.length === 1 ? branches[0] : { kind: "and", branches };
  }

  term() {
    const token = this.take();
    if (token === null) {
      throw new ExpressionError("unexpected end of expression");
    }
    if (token === "(") {
      const node = this.expression();
      if (this.take() !== ")") {
        throw new ExpressionError("missing closing parenthesis");
      }
      return node;
    }
    if (token === ")" || token === "AND" || token === "OR" || token === "WITH" || token === "/") {
      throw new ExpressionError(`unexpected token ${pyRepr(token)}`);
    }
    if (this.peek() === "WITH") {
      this.take();
      const exception = this.take();
      if (exception === null || exception === ")" || exception === "AND" || exception === "OR" || exception === "WITH" || exception === "/" || exception === "(") {
        throw new ExpressionError(`missing exception after WITH in ${pyRepr(token)}`);
      }
      return { kind: "lic", name: token, exception };
    }
    return { kind: "lic", name: token, exception: null };
  }
}

function parseExpression(expression) {
  return new Parser(tokenize(expression)).parse();
}

function expressionAtoms(node) {
  /** Every base license/exception pair mentioned anywhere in the tree. */
  if (node.kind === "lic") {
    return [node.exception === null ? node.name : `${node.name} WITH ${node.exception}`];
  }
  const atoms = [];
  for (const child of node.branches) {
    atoms.push(...expressionAtoms(child));
  }
  return atoms;
}

function atomAllowed(atom) {
  /** True when one license/exception atom is on the allowlist. */
  if (atom.includes(" WITH ")) {
    const [name, exception] = [atom.slice(0, atom.indexOf(" WITH ")), atom.slice(atom.indexOf(" WITH ") + 6)];
    return ALLOWED_WITH_EXCEPTIONS.has(`${name} WITH ${exception}`);
  }
  return ALLOWED_LICENSES.has(atom);
}

function choose(node) {
  /** Return the licenses selected by the policy, or null if unsatisfiable. */
  if (node.kind === "lic") {
    if (node.exception !== null) {
      if (ALLOWED_WITH_EXCEPTIONS.has(`${node.name} WITH ${node.exception}`)) {
        return [`${node.name} WITH ${node.exception}`];
      }
      return null;
    }
    return ALLOWED_LICENSES.has(node.name) ? [node.name] : null;
  }

  if (node.kind === "and") {
    const chosen = [];
    for (const child of node.branches) {
      const branch = choose(child);
      if (branch === null) return null;
      chosen.push(...branch);
    }
    return chosen;
  }

  for (const child of node.branches) {
    const branch = choose(child);
    if (branch !== null) return branch;
  }
  return null;
}

function evaluateExpression(expression) {
  /** Evaluate one declared expression against the policy. */
  let node;
  try {
    node = parseExpression(expression);
  } catch (error) {
    if (!(error instanceof ExpressionError)) throw error;
    return {
      allowed: false,
      chosen: [],
      atoms: [],
      reason: `unparseable license expression: ${error.message}`,
    };
  }

  const atoms = expressionAtoms(node);
  const chosen = choose(node);
  if (chosen === null) {
    let reason;
    if (atoms.some((atom) => DENIED_FAMILY_RE.test(atom.split(" ")[0]))) {
      reason =
        "copyleft-only expression outside the allowlist " +
        "(GPL/AGPL/SSPL/CPAL/OSL/EPL)";
    } else {
      reason = "license outside the allowlist";
    }
    return { allowed: false, chosen: [], atoms, reason };
  }

  return { allowed: true, chosen, atoms, reason: null };
}

// ---------------------------------------------------------------------------
// cargo metadata, packages and license texts
// ---------------------------------------------------------------------------

function gitRevision(root) {
  const proc = spawnSync("git", ["rev-parse", "HEAD"], {
    cwd: root,
    encoding: "utf8",
  });
  if (proc.error) return "unknown (no git metadata)";
  const revision = (proc.stdout ?? "").trim();
  if (proc.status !== 0 || !revision) return "unknown (no git metadata)";
  return revision;
}

function loadMetadata(root) {
  const proc = spawnSync("cargo", ["metadata", "--locked", "--format-version", "1"], {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 1024 * 1024 * 512,
  });
  if (proc.error) {
    process.stderr.write(
      "error: `cargo metadata --locked --format-version 1` failed\n" +
        (proc.error.message || "(no stderr)") +
        "\n",
    );
    process.exit(1);
  }
  if (proc.status !== 0) {
    const stderr = (proc.stderr ?? "").trim() || "(no stderr)";
    process.stderr.write(
      "error: `cargo metadata --locked --format-version 1` failed\n" + stderr + "\n",
    );
    process.exit(1);
  }
  try {
    return JSON.parse(proc.stdout);
  } catch (error) {
    process.stderr.write(`error: cannot parse cargo metadata: ${error.message}\n`);
    process.exit(1);
  }
}

function collectPackages(metadata) {
  /** Registry/git crates only; local workspace/path crates are Ferrobase's own. */
  const workspace = new Set(metadata.workspace_members);
  const records = [];
  for (const pkg of metadata.packages) {
    const source = pkg.source ?? "";
    if (workspace.has(pkg.id)) continue;
    if (!(source.startsWith("registry+") || source.startsWith("git+"))) {
      // A path dependency that is not a workspace member: it is local code
      // covered by LICENSE, not a third-party dependency.
      continue;
    }

    records.push({
      name: pkg.name,
      version: pkg.version,
      license: pkg.license ?? null,
      license_file: pkg.license_file ?? null,
      repository: pkg.repository ?? null,
      crate_dir: path.dirname(pkg.manifest_path),
    });
  }

  for (const record of records) {
    if (!record.license) {
      Object.assign(record, {
        allowed: false,
        chosen: [],
        atoms: [],
        reason: "no license or license_file metadata in Cargo.toml",
      });
      continue;
    }
    Object.assign(record, evaluateExpression(record.license));
  }

  records.sort(
    (left, right) =>
      cmpStr(left.name, right.name) ||
      cmpVersionKey(versionKey(left.version), versionKey(right.version)),
  );
  return records;
}

function normalizeLicenseText(raw) {
  let text = raw.toString("utf8");
  text = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const normalizedLines = [];
  for (const rawLine of text.split("\n")) {
    const line = pyRstrip(rawLine);
    if (!line && normalizedLines.length > 0 && !normalizedLines[normalizedLines.length - 1]) {
      continue;
    }
    normalizedLines.push(line);
  }
  return pyStripNewlines(normalizedLines.join("\n")) + "\n";
}

/** `fnmatch`-style match for the top-level patterns used above. */
function globMatch(name, pattern) {
  if (!pattern.includes("*") && !pattern.includes("?")) return name === pattern;
  let source = "^";
  for (const char of pattern) {
    if (char === "*") source += "[^/]*";
    else if (char === "?") source += "[^/]";
    else source += char.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  }
  source += "$";
  return new RegExp(source, "u").test(name);
}

function collectLicenseTexts(records) {
  /** Map normalized-text SHA-256 -> text plus the crates that ship it. */
  const texts = new Map();
  const withoutText = [];

  for (const record of records) {
    const crateDir = record.crate_dir;
    const candidates = [];
    if (record.license_file) {
      const declared = path.isAbsolute(record.license_file)
        ? record.license_file
        : path.join(crateDir, record.license_file);
      if (isFile(declared)) candidates.push(declared);
    }

    let dirents = [];
    try {
      dirents = fs.readdirSync(crateDir, { withFileTypes: true });
    } catch {
      dirents = [];
    }
    const entries = dirents
      .map((dirent) => {
        const full = path.join(crateDir, dirent.name);
        const stat = statOrNull(full);
        return { name: dirent.name, full, isFile: stat !== null && stat.isFile() };
      })
      .filter((entry) => entry.isFile)
      .sort((left, right) => cmpStr(left.name, right.name));

    for (const pattern of TEXT_PATTERNS) {
      for (const entry of entries) {
        if (globMatch(entry.name, pattern)) candidates.push(entry.full);
      }
    }

    const seen = new Set();
    let found = false;
    for (const candidate of candidates) {
      const key = candidate;
      if (seen.has(key)) continue;
      seen.add(key);
      let raw;
      try {
        raw = fs.readFileSync(candidate).subarray(0, MAX_FILE_BYTES);
      } catch {
        continue;
      }
      if (bytesAreBlank(raw)) continue;
      const text = normalizeLicenseText(raw);
      if (!pyStrip(text)) continue;
      const digest = sha256Hex(Buffer.from(text, "utf8"));
      let slot = texts.get(digest);
      if (!slot) {
        slot = { text, uses: [] };
        texts.set(digest, slot);
      }
      slot.uses.push([record.name, record.version, path.basename(candidate)]);
      found = true;
    }

    if (!found) withoutText.push(record);
  }

  for (const slot of texts.values()) {
    const unique = new Map();
    for (const use of slot.uses) unique.set(JSON.stringify(use), use);
    slot.uses = [...unique.values()].sort(
      (left, right) =>
        cmpStr(left[0], right[0]) ||
        cmpVersionKey(versionKey(left[1]), versionKey(right[1])) ||
        cmpStr(left[2], right[2]),
    );
  }
  return { texts, withoutText };
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

function mdCell(value) {
  /** Escape a value for a Markdown table cell. */
  return value.replace(/\\/g, "\\\\").replace(/\|/g, "\\|");
}

function codeSpan(value) {
  if (!value.includes("`")) return "`" + value + "`";
  return "`` " + value + " ``";
}

function fencedBlock(text) {
  const runs = text.match(/`+/g) ?? [];
  let longestRun = 0;
  for (const run of runs) longestRun = Math.max(longestRun, run.length);
  const fence = "`".repeat(Math.max(3, longestRun + 1));
  let body = text;
  if (!body.endsWith("\n")) body += "\n";
  return [fence, pyRstripNewlines(body), fence];
}

function packageLabel(record) {
  return `${record.name} ${record.version}`;
}

function plural(count, singular, suffix = "s") {
  return count === 1 ? `${count} ${singular}` : `${count} ${singular}${suffix}`;
}

function renderReport(metadata, root, packages = null) {
  /** Build the report text plus a small stats dict for CLI output. */
  const resolvedPackages = packages ?? collectPackages(metadata);
  const { texts, withoutText } = collectLicenseTexts(resolvedPackages);
  const revision = gitRevision(root);
  const lockHash = sha256Hex(fs.readFileSync(path.join(root, "Cargo.lock")));

  const blocked = resolvedPackages.filter((record) => !record.allowed);
  const allowedCount = resolvedPackages.length - blocked.length;
  const verdict = blocked.length === 0 ? "PASS" : "FAIL";
  const expressed = resolvedPackages.filter((record) => record.license);

  const lines = [
    "# Rust dependency licenses",
    "",
    "<!-- Generated by tools/gen-rust-licenses.mjs from Cargo.lock. Do not edit. -->",
    "",
    "This bundle covers every Rust crate that Ferrobase's workspace resolves",
    "through `Cargo.lock`: the crates linked into the shipped `ferrobase`",
    "binary as well as the build-, dev- and platform-specific crates that the",
    "workspace pins. Ferrobase's own `ferrobase-*` workspace crates are MIT",
    "code covered by [`LICENSE`](../LICENSE) and are excluded.",
    "",
    "The report is generated, never hand-edited. The",
    "`node tools/gen-rust-licenses.mjs --check` mode rebuilds it in memory",
    "and exits non-zero on drift or on a dependency outside the policy below,",
    "so it can gate CI and packaging.",
    "",
    "## Provenance",
    "",
    "| Field | Value |",
    "|---|---|",
    "| Source revision (`git rev-parse HEAD`) | `" + revision + "` |",
    "| `Cargo.lock` SHA-256 | `" + lockHash + "` |",
    "| Generation command | `node tools/gen-rust-licenses.mjs` |",
    "| Drift / policy check | `node tools/gen-rust-licenses.mjs --check` |",
    `| Registry and git packages | ${resolvedPackages.length} |`,
    `| Unique license texts | ${texts.size} |`,
    `| License policy | **${verdict}** |`,
    "",
    "`Source revision` is the commit that produced this file. Committing the",
    "file moves `HEAD`, so `--check` treats that one row as advisory; every",
    "other byte, including the `Cargo.lock` hash and all package rows, is",
    "compared strictly.",
    "",
    "## Where this bundle ships",
    "",
    "| Artifact | Location |",
    "|---|---|",
    "| Source tree | `docs/RUST_DEPENDENCIES.md` |",
    "| Release archives | `docs/RUST_DEPENDENCIES.md` inside the tarball |",
    "| Container image | `/usr/share/licenses/ferrobase/RUST_DEPENDENCIES.md` |",
    "",
    "## License summary",
    "",
    "Declared SPDX expressions exactly as written in each crate's `Cargo.toml`.",
    "",
    "| SPDX expression | Packages |",
    "|---|---:|",
  ];

  const counts = new Map();
  for (const record of resolvedPackages) {
    const key = record.license || "(no license metadata)";
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  const countRows = [...counts.entries()].sort(
    (left, right) => right[1] - left[1] || cmpStr(left[0], right[0]),
  );
  for (const [expression, count] of countRows) {
    lines.push(`| ${mdCell(codeSpan(expression))} | ${count} |`);
  }
  lines.push(
    `| **Total** | **${resolvedPackages.length}** |`,
    "",
    "## License policy",
    "",
    "Ferrobase is MIT-licensed and distributed as source, release archives and",
    "a container image. A dependency is accepted when its declared expression",
    "can be satisfied using only these licenses:",
    "",
    "`0BSD`, `Apache-2.0` (including the `LLVM-exception`), `BSD-2-Clause`,",
    "`BSD-3-Clause`, `BSL-1.0`, `CC0-1.0`, `CDLA-Permissive-2.0`, `ISC`,",
    "`MIT`, `MIT-0`, `Unicode-3.0` (the current SPDX identifier for the",
    "Unicode/DFS license), `Unlicense`, `Zlib`.",
    "",
    "Evaluation rules:",
    "",
    "- `A OR B`: one branch is enough, so the expression is accepted when any",
    "  branch is on the allowlist; the report records which branch is used.",
    "- `A AND B`: every branch must be on the allowlist.",
    "- `A WITH E`: accepted only for `Apache-2.0 WITH LLVM-exception`.",
    "- The legacy crates.io slash spelling (`MIT/Apache-2.0`,",
    "  `Unlicense/MIT`) means `OR`; the tables keep the declared spelling and",
    "  flag the interpretation in the `Notes` column.",
    "- Expressions whose only branches are GPL, AGPL, SSPL, CPAL, OSL or EPL",
    "  fail the check, as does any crate with no `license`/`license_file`",
    "  metadata or an expression that cannot be parsed.",
    "",
    `**Verdict: ${verdict}** — ${allowedCount} of ${resolvedPackages.length} packages allowed,`,
    `${blocked.length} blocked.`,
    "",
  );

  // OR choices that select an allowed branch and drop one that is not.
  const rationale = new Map();
  for (const record of expressed) {
    if (!record.allowed) continue;
    const unused = record.atoms.filter((atom) => !record.chosen.includes(atom));
    if (unused.some((atom) => !atomAllowed(atom))) {
      const bucket = rationale.get(record.license);
      if (bucket) bucket.push(record);
      else rationale.set(record.license, [record]);
    }
  }

  if (rationale.size > 0) {
    lines.push(
      "### OR choices on record",
      "",
      "These expressions include a branch that is outside the allowlist",
      "(copyleft or otherwise). The policy is satisfied by the branch named",
      "below; Ferrobase does not rely on, and does not need to comply with,",
      "the unused branch.",
      "",
    );
    for (const expression of [...rationale.keys()].sort(cmpStr)) {
      const users = rationale.get(expression);
      const usedBy = users.map((item) => codeSpan(packageLabel(item))).join(", ");
      const chosen = users[0].chosen.map((atom) => "`" + atom + "`").join(" + ");
      const unused = users[0].atoms.filter((atom) => !users[0].chosen.includes(atom));
      const unusedText = unused.map((atom) => "`" + atom + "`").join(", ");
      lines.push(
        `- \`${expression}\` — satisfied by ${chosen}; unused branch(es): ` +
          `${unusedText}. Used by: ${usedBy}.`,
      );
    }
    lines.push("");
  }

  if (blocked.length > 0) {
    lines.push(
      "### Blocked packages",
      "",
      "| Crate | Version | Declared license | Reason |",
      "|---|---|---|---|",
    );
    for (const record of blocked) {
      lines.push(
        "| " +
          `${mdCell(record.name)} | ${mdCell(record.version)} | ` +
          `${mdCell(codeSpan(record.license || "—"))} | ` +
          `${mdCell(record.reason || "not allowed")} |`,
      );
    }
    lines.push("");
  }

  lines.push(
    "## Packages",
    "",
    "One row per crate, sorted by crate name and then version. `Repository` is",
    "the URL declared in the crate manifest (`—` when none is declared). The",
    "`Notes` column flags legacy slash expressions, `license_file` metadata,",
    "missing license metadata and OR choices that drop a non-permissive branch.",
    "",
    "| Crate | Version | License (declared) | Repository | Notes |",
    "|---|---|---|---|---|",
  );

  for (const record of resolvedPackages) {
    const notes = [];
    if (!record.license) notes.push("no `license` field in Cargo.toml");
    if (record.license_file) notes.push("`license_file` = `" + record.license_file + "`");
    if (record.license && record.license.includes("/") && !record.license.includes(" OR ")) {
      notes.push("legacy `A/B` form read as `A OR B`");
    }
    if (record.allowed) {
      const unused = record.atoms.filter((atom) => !record.chosen.includes(atom));
      if (unused.some((atom) => !atomAllowed(atom))) {
        notes.push(
          "policy satisfied via " +
            record.chosen.map((atom) => "`" + atom + "`").join(" + ") +
            "; " +
            unused
              .filter((atom) => !atomAllowed(atom))
              .map((atom) => "`" + atom + "`")
              .join(", ") +
            " unused",
        );
      }
    }
    lines.push(
      "| " +
        `${mdCell(codeSpan(record.name))} | ${mdCell(record.version)} | ` +
        `${mdCell(record.license ? codeSpan(record.license) : "—")} | ` +
        `${mdCell(record.repository || "—")} | ` +
        `${mdCell(notes.length > 0 ? notes.join("; ") : "—")} |`,
    );
  }
  lines.push("");

  // Appendix: deduplicated license texts.
  const ordered = [...texts.entries()].sort(
    (left, right) => right[1].uses.length - left[1].uses.length || cmpStr(left[0], right[0]),
  );
  const covered = resolvedPackages.length - withoutText.length;
  lines.push(
    "## License texts (appendix)",
    "",
    "Each crate's unpacked source directory, as reported by `cargo metadata`,",
    "was searched for top-level `LICENSE*`, `LICENCE*`, `COPYING*`, `NOTICE*`",
    "and `UNLICENSE*` files plus any `license_file` declared in `Cargo.toml`.",
    "Texts are normalized (CRLF to LF, trailing spaces and repeated blank",
    "lines removed) and deduplicated by the SHA-256 of the normalized text,",
    "so a license shared by many crates appears once. Apart from that",
    "whitespace normalization the texts are reproduced verbatim.",
    "",
    `${covered} of ${resolvedPackages.length} packages ship at least one license text`,
    `file; ${texts.size} unique texts cover them. The remaining`,
    `${withoutText.length} packages are listed at the end with their declared`,
    "SPDX license.",
    "",
  );

  let index = 0;
  for (const [digest, slot] of ordered) {
    index += 1;
    const uses = slot.uses;
    const names = uses
      .map(([name, version, filename]) => codeSpan(`${name} ${version} (${filename})`))
      .join(", ");
    lines.push(
      `### Text ${index} — ${plural(uses.length, "package")} — \`sha256:${digest.slice(0, 16)}\``,
      "",
      `Used by: ${names}`,
      "",
    );
    let body = slot.text;
    let truncated = false;
    if (pyListLength(body) > MAX_TEXT_CHARS) {
      let head = pyListSlice(body, 0, MAX_TEXT_CHARS);
      if (head.includes("\n")) {
        head = head.slice(0, head.lastIndexOf("\n"));
      }
      body = head + "\n";
      truncated = true;
    }
    lines.push(...fencedBlock(pyRstripNewlines(body)));
    if (truncated) {
      lines.push(
        "",
        `_[Truncated at ${MAX_TEXT_CHARS} characters; the full text is in`,
        "the crate's source archive.]_",
      );
    }
    lines.push("");
  }

  lines.push(
    "## Packages without a bundled license text",
    "",
    "These crates publish no license file in their archive. The declared SPDX",
    "expression from their `Cargo.toml` is authoritative; the upstream",
    "repository (column) carries the notice.",
    "",
    "| Crate | Version | Declared license | Repository |",
    "|---|---|---|---|",
  );
  const sortedWithoutText = [...withoutText].sort(
    (left, right) =>
      cmpStr(left.name, right.name) ||
      cmpVersionKey(versionKey(left.version), versionKey(right.version)),
  );
  for (const record of sortedWithoutText) {
    lines.push(
      "| " +
        `${mdCell(codeSpan(record.name))} | ${mdCell(record.version)} | ` +
        `${mdCell(record.license ? codeSpan(record.license) : "—")} | ` +
        `${mdCell(record.repository || "—")} |`,
    );
  }
  lines.push("");

  const stats = {
    packages: resolvedPackages.length,
    allowed: allowedCount,
    blocked,
    texts: texts.size,
    without_text: withoutText.length,
  };
  return { report: lines.join("\n"), stats };
}

function reportBlocked(blocked) {
  process.stderr.write("error: license policy failed for:\n");
  for (const record of blocked) {
    process.stderr.write(
      `  ${record.name} ${record.version}: ` +
        `${record.license || "(no license metadata)"} — ${record.reason}\n`,
    );
  }
}

function stripRevisionRow(text) {
  return text.replace(
    REVISION_ROW_RE,
    "| Source revision (`git rev-parse HEAD`) | `<ignored>` |",
  );
}

// ---------------------------------------------------------------------------
// Unified diff (port of difflib.SequenceMatcher / unified_diff)
// ---------------------------------------------------------------------------

class SequenceMatcher {
  constructor(a, b) {
    this.a = a;
    this.b = b;
    this.matchingBlocks = null;
    this.opcodes = null;
    this.chainB();
  }

  chainB() {
    const b = this.b;
    const b2j = new Map();
    for (let index = 0; index < b.length; index += 1) {
      const element = b[index];
      let indices = b2j.get(element);
      if (!indices) {
        indices = [];
        b2j.set(element, indices);
      }
      indices.push(index);
    }
    const popular = new Set();
    if (b.length >= 200) {
      const ntest = Math.floor(b.length / 100) + 1;
      for (const [element, indices] of b2j) {
        if (indices.length > ntest) popular.add(element);
      }
      for (const element of popular) b2j.delete(element);
    }
    this.b2j = b2j;
    this.bpopular = popular;
  }

  findLongestMatch(alo, ahi, blo, bhi) {
    const a = this.a;
    const b = this.b;
    const b2j = this.b2j;
    let besti = alo;
    let bestj = blo;
    let bestsize = 0;
    let j2len = new Map();
    for (let i = alo; i < ahi; i += 1) {
      const newj2len = new Map();
      for (const j of b2j.get(a[i]) ?? []) {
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

    while (
      besti > alo &&
      bestj > blo &&
      a[besti - 1] === b[bestj - 1]
    ) {
      besti -= 1;
      bestj -= 1;
      bestsize += 1;
    }
    while (
      besti + bestsize < ahi &&
      bestj + bestsize < bhi &&
      a[besti + bestsize] === b[bestj + bestsize]
    ) {
      bestsize += 1;
    }

    return [besti, bestj, bestsize];
  }

  getMatchingBlocks() {
    if (this.matchingBlocks !== null) return this.matchingBlocks;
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
    matchingBlocks.sort((left, right) => left[0] - right[0] || left[1] - right[1] || left[2] - right[2]);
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
    return this.matchingBlocks;
  }

  getOpcodes() {
    if (this.opcodes !== null) return this.opcodes;
    let i = 0;
    let j = 0;
    const answer = [];
    for (const [ai, bj, size] of this.getMatchingBlocks()) {
      let tag = "";
      if (i < ai && j < bj) tag = "replace";
      else if (i < ai) tag = "delete";
      else if (j < bj) tag = "insert";
      if (tag) answer.push([tag, i, ai, j, bj]);
      i = ai + size;
      j = bj + size;
      if (size) answer.push(["equal", ai, i, bj, j]);
    }
    this.opcodes = answer;
    return answer;
  }

  getGroupedOpcodes(n) {
    let codes = this.getOpcodes();
    if (codes.length === 0) codes = [["equal", 0, 1, 0, 1]];
    else codes = codes.map((code) => [...code]);
    if (codes[0][0] === "equal") {
      const [tag, i1, i2, j1, j2] = codes[0];
      codes[0] = [tag, Math.max(i1, i2 - n), i2, Math.max(j1, j2 - n), j2];
    }
    if (codes[codes.length - 1][0] === "equal") {
      const [tag, i1, i2, j1, j2] = codes[codes.length - 1];
      codes[codes.length - 1] = [tag, i1, Math.min(i2, i1 + n), j1, Math.min(j2, j1 + n)];
    }
    const nn = n + n;
    let group = [];
    const groups = [];
    for (const [tag, i1, i2, j1, j2] of codes) {
      if (tag === "equal" && i2 - i1 > nn) {
        group.push([tag, i1, Math.min(i2, i1 + n), j1, Math.min(j2, j1 + n)]);
        groups.push(group);
        group = [];
        const nexti1 = Math.max(i1, i2 - n);
        const nextj1 = Math.max(j1, j2 - n);
        group.push([tag, nexti1, i2, nextj1, j2]);
        continue;
      }
      group.push([tag, i1, i2, j1, j2]);
    }
    if (!(group.length === 1 && group[0][0] === "equal")) groups.push(group);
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

function unifiedDiff(a, b, fromfile, tofile, n = 3) {
  const out = [];
  let started = false;
  for (const group of new SequenceMatcher(a, b).getGroupedOpcodes(n)) {
    if (!started) {
      started = true;
      out.push(`--- ${fromfile}`);
      out.push(`+++ ${tofile}`);
    }
    const first = group[0];
    const last = group[group.length - 1];
    out.push(
      `@@ -${formatRangeUnified(first[1], last[2])} +${formatRangeUnified(first[3], last[4])} @@`,
    );
    for (const [tag, i1, i2, j1, j2] of group) {
      if (tag === "equal") {
        for (let index = i1; index < i2; index += 1) out.push(" " + a[index]);
        continue;
      }
      if (tag === "replace" || tag === "delete") {
        for (let index = i1; index < i2; index += 1) out.push("-" + a[index]);
      }
      if (tag === "replace" || tag === "insert") {
        for (let index = j1; index < j2; index += 1) out.push("+" + b[index]);
      }
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

const PROG = path.basename(process.argv[1] ?? "gen-rust-licenses.mjs");

const USAGE =
  `usage: ${PROG} [-h] [--check] [--quiet] [--strict-revision]\n` +
  `${" ".repeat("usage: ".length + PROG.length + 1)}[--output OUTPUT]`;

const HELP = `${USAGE}

Generate or verify Ferrobase's Rust dependency license bundle.

options:
  -h, --help            show this help message and exit
  --check               regenerate in memory and fail if the committed file has
                        drifted
  --quiet               suppress success/failure chatter (errors still go to
                        stderr)
  --strict-revision     with --check, also fail when the advisory Source
                        revision row is stale (full byte-for-byte comparison)
  --output OUTPUT       report path (default: docs/RUST_DEPENDENCIES.md)
`;

function argError(message) {
  process.stderr.write(USAGE + "\n");
  process.stderr.write(`${PROG}: error: ${message}\n`);
  process.exit(2);
}

const LONG_OPTIONS = ["--check", "--quiet", "--strict-revision", "--output", "--help"];

function parseArgs(argv) {
  const args = { check: false, quiet: false, strict_revision: false, output: DEFAULT_OUTPUT };

  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index];
    if (token === "-h") {
      process.stdout.write(HELP);
      process.exit(0);
    }
    if (!token.startsWith("--")) {
      argError(`unrecognized arguments: ${token}`);
    }

    let name = token;
    let inlineValue = null;
    const equals = token.indexOf("=");
    if (equals !== -1) {
      name = token.slice(0, equals);
      inlineValue = token.slice(equals + 1);
    }

    if (!LONG_OPTIONS.includes(name)) {
      const matches = LONG_OPTIONS.filter((option) => option.startsWith(name));
      if (matches.length === 1) {
        name = matches[0];
      } else if (matches.length > 1) {
        argError(`ambiguous option: ${name} could match ${matches.join(", ")}`);
      } else {
        argError(`unrecognized arguments: ${token}`);
      }
    }

    if (name === "--help") {
      process.stdout.write(HELP);
      process.exit(0);
    }

    if (name === "--output") {
      let value = inlineValue;
      if (value === null) {
        const next = argv[index + 1];
        if (next === undefined || (next.startsWith("-") && next !== "-")) {
          argError("argument --output: expected one argument");
        }
        value = next;
        index += 1;
      }
      args.output = value;
      continue;
    }

    if (inlineValue !== null) {
      argError(`argument ${name}: ignored explicit argument ${pyRepr(inlineValue)}`);
    }
    if (name === "--check") args.check = true;
    else if (name === "--quiet") args.quiet = true;
    else if (name === "--strict-revision") args.strict_revision = true;
  }

  return args;
}

/** Collapse "." segments and duplicate slashes, keep ".." like `pathlib`. */
function pyStrPath(value) {
  const absolute = value.startsWith("/");
  const segments = value.split("/").filter((segment) => segment !== "" && segment !== ".");
  return (absolute ? "/" : "") + segments.join("/");
}

function main(argv) {
  const args = parseArgs(argv);

  let output = pyStrPath(args.output);
  if (!path.isAbsolute(output)) {
    output = pyStrPath(ROOT + "/" + output);
  }

  const metadata = loadMetadata(ROOT);
  const packages = collectPackages(metadata);
  const { report, stats } = renderReport(metadata, ROOT, packages);
  const blocked = stats.blocked;

  if (args.check) {
    // The gate must fail on a disallowed dependency even if a previous run
    // committed the (already failing) report verbatim.
    if (blocked.length > 0) {
      reportBlocked(blocked);
      return 1;
    }

    if (!isFile(output)) {
      process.stderr.write(`error: ${output} does not exist; run the generator\n`);
      return 1;
    }

    const committedBytes = fs.readFileSync(output);
    if (committedBytes.equals(Buffer.from(report, "utf8"))) {
      if (!args.quiet) {
        process.stdout.write(`${output} is up to date; license policy PASS\n`);
        process.stdout.write(
          `  ${stats.packages} third-party packages checked, ` +
            `${stats.texts} unique license texts\n`,
        );
      }
      return 0;
    }

    const committed = committedBytes.toString("utf8");
    if (
      !args.strict_revision &&
      stripRevisionRow(committed) === stripRevisionRow(report)
    ) {
      if (!args.quiet) {
        process.stderr.write(
          `${output} content is up to date (only the advisory Source ` +
            "revision row differs); license policy PASS\n",
        );
      }
      return 0;
    }

    process.stderr.write(
      `error: ${output} is out of date; run ` +
        "`node tools/gen-rust-licenses.mjs`\n",
    );
    const diff = unifiedDiff(
      pySplitLines(committed),
      pySplitLines(report),
      output,
      "regenerated",
      2,
    );
    for (const line of diff.slice(0, 80)) {
      process.stderr.write(line + "\n");
    }
    if (diff.length > 80) {
      process.stderr.write(`... ${diff.length - 80} more diff lines\n`);
    }
    return 1;
  }

  makeDirRecursive(path.dirname(output));
  // Write bytes so the file is byte-identical on every platform (no CRLF
  // translation), which is what `--check` compares.
  fs.writeFileSync(output, Buffer.from(report, "utf8"));
  const size = fs.statSync(output).size;

  if (!args.quiet) {
    process.stdout.write(`wrote ${output} (${size} bytes)\n`);
    process.stdout.write(`  third-party packages: ${stats.packages}\n`);
    process.stdout.write(`  unique license texts: ${stats.texts}\n`);
    process.stdout.write(`  license policy: ${blocked.length === 0 ? "PASS" : "FAIL"}\n`);
  }

  if (size > SOFT_SIZE_WARN_BYTES) {
    process.stderr.write(
      `warning: ${output} is ${size} bytes; the bundle is meant to stay ` +
        "under roughly 2 MB\n",
    );
  }

  if (blocked.length > 0) {
    reportBlocked(blocked);
    return 1;
  }
  return 0;
}

process.exitCode = main(process.argv.slice(2));