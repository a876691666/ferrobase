#!/usr/bin/env node
/**
 * Build and verify the four release archives for P0.2.
 *
 *   node tools/release/package.mjs [options]
 *
 * For every target in the `.github/workflows/release.yml` matrix this script
 *
 *   1. builds `ferrobase-cli` with
 *      `cargo build --release --locked -p ferrobase-cli --target <target>`,
 *   2. stages exactly the shipped files (`ferrobase`, `README.md`, `LICENSE`,
 *      `THIRD_PARTY_NOTICES.md`, `production.md`, `docs/RUST_DEPENDENCIES.md`),
 *   3. writes `ferrobase-<version>-<target>.tar.gz` plus `.sha256`,
 *   4. verifies the archive: checksum, exact tar member list, extracted file
 *      hashes, file modes, and `<ferrobase> --version` from the archive.
 *
 * The tar stream is assembled in-process (ustar + deterministic gzip) instead
 * of shelling out to `tar`, so the same inputs produce the same archive bytes
 * on macOS and Linux: entries are sorted, uid/gid are 0, mtimes come from
 * SOURCE_DATE_EPOCH (default 2024-01-01T00:00:00Z) and the gzip header carries
 * no filename or wall-clock timestamp. The binary itself must still be built
 * deterministically by cargo; this script only makes the *packaging* step
 * reproducible.
 *
 * Node 22 built-ins only. Docker is only used when a target cannot be built or
 * executed on the host, and must be requested explicitly with --docker-image
 * (build) / --run-image (verification).
 *
 * Examples:
 *
 *   # Everything native (Linux CI or four platform runners):
 *   node tools/release/package.mjs --dist dist
 *
 *   # Linux targets from an arm64 macOS host, toolchain prepared in Docker:
 *   node tools/release/package.mjs --target aarch64-unknown-linux-gnu \
 *     --docker-image rust:1.97-bookworm
 *   node tools/release/package.mjs --target x86_64-unknown-linux-gnu \
 *     --docker-image rust:1.97-bookworm \
 *     --docker-prepare 'apt-get update && apt-get install -y gcc-x86-64-linux-gnu && export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc'
 *
 *   # Verify archives without rebuilding (also runs each binary --version):
 *   node tools/release/package.mjs --verify-only --dist dist
 */

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import zlib from 'node:zlib';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_REPO = path.resolve(SCRIPT_DIR, '..', '..');

/** The four targets from .github/workflows/release.yml, in matrix order. */
const TARGETS = [
  'x86_64-unknown-linux-gnu',
  'aarch64-unknown-linux-gnu',
  'aarch64-apple-darwin',
  'x86_64-apple-darwin',
];

/**
 * Exactly what a release archive contains. `source` is relative to the repo
 * root, `target` is the path inside the archive/staging directory. The Rust
 * license bundle keeps its `docs/` parent because THIRD_PARTY_NOTICES.md and
 * docs/licensing.md link to it at that path.
 */
const RELEASE_FILES = [
  { source: 'README.md', target: 'README.md', mode: 0o644 },
  { source: 'LICENSE', target: 'LICENSE', mode: 0o644 },
  { source: 'THIRD_PARTY_NOTICES.md', target: 'THIRD_PARTY_NOTICES.md', mode: 0o644 },
  { source: 'docs/production.md', target: 'production.md', mode: 0o644 },
  { source: 'docs/RUST_DEPENDENCIES.md', target: 'docs/RUST_DEPENDENCIES.md', mode: 0o644 },
];

const BINARY_NAME = 'ferrobase';
const BINARY_MODE = 0o755;

/** Fixed mtime for every tar member unless SOURCE_DATE_EPOCH says otherwise. */
const DEFAULT_MTIME = 1704067200; // 2024-01-01T00:00:00Z

const HELP = `Usage: node tools/release/package.mjs [options]

Build (unless --verify-only/--skip-build) and verify ferrobase release archives.

Options:
  --target <triple>        Target to process; repeatable. Default: all four
                           matrix targets (${TARGETS.join(', ')}).
  --dist <dir>             Output directory for archives (default: <repo>/dist).
  --version <x.y.z>        Override the version read from cargo metadata.
  --verify-only            Do not build or stage; verify existing archives.
  --skip-build             Reuse target/<triple>/release/ferrobase if present.
  --target-dir <dir>       Cargo target directory (default: <repo>/target).
  --docker-image <image>   Build non-native targets inside this Docker image.
  --docker-platform <p>    Platform passed to docker run (e.g. linux/amd64).
  --docker-prepare <cmd>   Shell command run in the container before cargo,
                           for toolchain preparation (see examples in header).
  --docker-target-volume <name>
                           Docker volume for the container-side cargo target
                           directory (default: ferrobase-release-target). The
                           finished binary is copied back to --target-dir.
  --run-image <image>      Image used to run archive binaries that the host
                           cannot execute directly (default: debian:bookworm-slim).
  --cargo-registry-volume <name>
                           Docker volume for the crates.io cache used by
                           --docker-image builds (default: ferrobase-release-cargo-registry).
  --cargo-registry-mount <dir>
                           Bind-mount an existing cargo registry directory at
                           /usr/local/cargo/registry instead of using a Docker
                           volume (reuses the host crate cache, no downloads).
  --keep-staging           Keep dist/.staging after packaging.
  --json                   Print a machine-readable summary after the table.
  --help, -h               Show this help.

Exit code: 0 when every requested target passed, 1 when any target is blocked
or failed. Blocked targets never abort the remaining targets.
`;

/* ------------------------------------------------------------------ utils */

function log(message) {
  process.stdout.write(`${message}\n`);
}

function sha256(buffer) {
  return createHash('sha256').update(buffer).digest('hex');
}

function sha256File(file) {
  return sha256(fs.readFileSync(file));
}

/** Run a command, streaming its output. Throws on non-zero exit. */
function run(command, args, { cwd, env, quiet = false } = {}) {
  const printable = [command, ...args].map((part) => (part.includes(' ') ? JSON.stringify(part) : part)).join(' ');
  log(`$ ${printable}`);
  const result = spawnSync(command, args, {
    cwd,
    env: { ...process.env, ...env },
    stdio: quiet ? ['ignore', 'pipe', 'pipe'] : 'inherit',
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  });
  if (result.error) {
    throw new Error(`failed to spawn \`${command}\`: ${result.error.message}`);
  }
  if (result.status !== 0) {
    const detail = quiet && result.stderr ? `\n${result.stderr.trim()}` : '';
    throw new Error(`\`${printable}\` exited with ${result.status ?? result.signal}${detail}`);
  }
  return result;
}

/** Run a command and return {status, stdout, stderr} without throwing. */
function capture(command, args, { cwd, env } = {}) {
  const result = spawnSync(command, args, {
    cwd,
    env: { ...process.env, ...env },
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  });
  if (result.error) {
    return { status: null, stdout: '', stderr: result.error.message };
  }
  return { status: result.status, stdout: result.stdout ?? '', stderr: result.stderr ?? '' };
}

function mkdirp(dir) {
  fs.mkdirSync(dir, { recursive: true });
}

function rmrf(target) {
  fs.rmSync(target, { recursive: true, force: true });
}

/** Recursively list regular files/symlinks/dirs under `dir`, repo-relative. */
function walk(dir) {
  const out = [];
  const visit = (current) => {
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const abs = path.join(current, entry.name);
      const rel = path.relative(dir, abs).split(path.sep).join('/');
      if (entry.isDirectory()) {
        out.push({ rel, type: 'dir' });
        visit(abs);
      } else if (entry.isSymbolicLink()) {
        out.push({ rel, type: 'symlink' });
      } else if (entry.isFile()) {
        out.push({ rel, type: 'file' });
      } else {
        out.push({ rel, type: 'other' });
      }
    }
  };
  visit(dir);
  return out;
}

function targetOs(target) {
  if (target.endsWith('-apple-darwin')) return 'darwin';
  if (target.endsWith('-unknown-linux-gnu')) return 'linux';
  return 'unknown';
}

function targetArch(target) {
  if (target.startsWith('aarch64-')) return 'arm64';
  if (target.startsWith('x86_64-')) return 'x64';
  return 'unknown';
}

function archMatchesHost(target) {
  return targetArch(target) === process.arch;
}

function osMatchesHost(target) {
  return targetOs(target) === process.platform;
}

function targetPlatform(target) {
  if (targetOs(target) !== 'linux') return null;
  return targetArch(target) === 'arm64' ? 'linux/arm64' : 'linux/amd64';
}

/** Version of the `ferrobase-cli` package from cargo metadata. */
function cargoMetadataVersion(repo) {
  const result = capture('cargo', ['metadata', '--no-deps', '--format-version', '1', '--locked'], { cwd: repo });
  if (result.status !== 0) {
    throw new Error(`cargo metadata failed: ${result.stderr.trim()}`);
  }
  const metadata = JSON.parse(result.stdout);
  const pkg = metadata.packages.find((candidate) => candidate.name === 'ferrobase-cli');
  if (!pkg) throw new Error('cargo metadata did not report a ferrobase-cli package');
  return pkg.version;
}

/* ------------------------------------------------------------ tar + gzip */

function writeOctal(buffer, value, offset, length) {
  const digits = length - 1;
  const encoded = value.toString(8);
  if (encoded.length > digits) {
    throw new Error(`tar field overflow at ${offset}: ${value}`);
  }
  buffer.write(encoded.padStart(digits, '0'), offset, digits, 'ascii');
  buffer[offset + digits] = 0;
}

/**
 * One 512-byte POSIX ustar header. Names are short enough for the 100-byte
 * prefix field, so no PAX/GNU extensions are needed.
 */
function tarHeader(name, { mode, size, mtime, type }) {
  const header = Buffer.alloc(512);
  writeOctal(header, mode, 100, 8);
  writeOctal(header, 0, 108, 8); // uid
  writeOctal(header, 0, 116, 8); // gid
  writeOctal(header, size, 124, 12);
  writeOctal(header, mtime, 136, 12);
  header.fill(0x20, 148, 156); // checksum field is spaces while summing
  header.write(type, 156, 1, 'ascii');
  header.write('ustar\u0000', 257, 6, 'ascii');
  header.write('00', 263, 2, 'ascii');
  header.write('root', 265, 4, 'ascii');
  header.write('root', 297, 4, 'ascii');
  writeOctal(header, 0, 329, 8); // devmajor
  writeOctal(header, 0, 337, 8); // devminor
  header.write(name, 0, 100, 'utf8');
  let sum = 0;
  for (const byte of header) sum += byte;
  header.write(sum.toString(8).padStart(6, '0'), 148, 6, 'ascii');
  header[154] = 0;
  header[155] = 0x20;
  return header;
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c >>> 0;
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

/** gzip stream with fixed header bytes (mtime 0, XFL 2, OS 255 = unknown). */
function gzipDeterministic(data) {
  const deflated = zlib.deflateRawSync(data, { level: 9 });
  const header = Buffer.from([0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff]);
  const trailer = Buffer.alloc(8);
  trailer.writeUInt32LE(crc32(data), 0);
  trailer.writeUInt32LE(data.length >>> 0, 4);
  return Buffer.concat([header, deflated, trailer]);
}

/**
 * Serialize `entries` ({name, type: '0'|'5', mode, data}) to ustar bytes.
 * Order is the caller's responsibility (it is fixed and sorted).
 */
function buildTar(entries, mtime) {
  const chunks = [];
  for (const entry of entries) {
    const data = entry.type === '5' ? Buffer.alloc(0) : entry.data;
    if (!data) throw new Error(`tar entry ${entry.name} has no data`);
    chunks.push(
      tarHeader(entry.name, {
        mode: entry.mode,
        size: data.length,
        mtime,
        type: entry.type,
      }),
    );
    if (data.length > 0) {
      chunks.push(data);
      const padding = (512 - (data.length % 512)) % 512;
      if (padding > 0) chunks.push(Buffer.alloc(padding));
    }
  }
  chunks.push(Buffer.alloc(1024)); // two zero blocks end the archive
  return Buffer.concat(chunks);
}

/* ------------------------------------------------------------- discovery */

function resolveVersion(repo, override) {
  if (override) {
    if (!/^\d+\.\d+\.\d+/.test(override)) throw new Error(`--version must look like x.y.z, got ${override}`);
    return override;
  }
  return cargoMetadataVersion(repo);
}

function archiveBase(version, target) {
  return `ferrobase-${version}-${target}`;
}

/* ---------------------------------------------------------------- build */

function buildNative({ target, repo, targetDir }) {
  const env = {};
  // Keep cross-built Intel binaries runnable on older macOS releases, matching
  // the release workflow.
  if (targetOs(target) === 'darwin') env.MACOSX_DEPLOYMENT_TARGET = process.env.MACOSX_DEPLOYMENT_TARGET ?? '11.0';
  run('cargo', ['build', '--release', '--locked', '-p', 'ferrobase-cli', '--target', target, '--target-dir', targetDir], {
    cwd: repo,
    env,
  });
}

function buildInDocker({ target, repo, targetDir, image, platform, prepare, registryVolume, registryMount, targetVolume }) {
  // Compile into a Docker volume (ext4 inside the VM) rather than into the
  // bind-mounted host directory: Docker Desktop's virtiofs layer intermittently
  // loses freshly created rlibs under parallel rustc load, which shows up as
  // spurious "can't find crate" errors. Only the finished binary is copied to
  // the bind mount at the end.
  const script = [
    'set -euo pipefail',
    prepare ?? null,
    `cargo build --release --locked -p ferrobase-cli --target ${target} --target-dir /target`,
    `mkdir -p /out/${target}/release`,
    `cp /target/${target}/release/${BINARY_NAME} /out/${target}/release/${BINARY_NAME}`,
  ]
    .filter(Boolean)
    .join('\n');
  const args = ['run', '--rm'];
  if (platform) args.push('--platform', platform);
  args.push(
    '-v', `${repo}:/src:ro`,
    '-v', `${targetDir}:/out`,
    '-v', `${targetVolume}:/target`,
    // Persist the crates.io cache across container runs; without it every
    // target re-downloads the full dependency graph. Pass a different volume
    // name if several targets are built concurrently.
    '-v', `${registryMount ?? registryVolume}:/usr/local/cargo/registry`,
    '-w', '/src',
  );
  if (targetOs(target) === 'darwin') args.push('-e', `MACOSX_DEPLOYMENT_TARGET=${process.env.MACOSX_DEPLOYMENT_TARGET ?? '11.0'}`);
  // `-c`, not `-lc`: a login shell resets PATH and loses the image's rustup
  // toolchain (`/usr/local/cargo/bin`).
  args.push(image, 'bash', '-c', script);
  run('docker', args);
}

/* --------------------------------------------------------------- package */

function stageRelease({ repo, targetDir, target, version, dist }) {
  const binary = path.join(targetDir, target, 'release', BINARY_NAME);
  if (!fs.existsSync(binary)) {
    throw new Error(`missing built binary: ${binary}`);
  }
  const stagingDir = path.join(dist, '.staging', `${archiveBase(version, target)}`);
  rmrf(stagingDir);
  mkdirp(stagingDir);

  const entries = [
    { name: './', type: '5', mode: 0o755, data: null },
    { name: './docs/', type: '5', mode: 0o755, data: null },
  ];

  const binaryTarget = path.join(stagingDir, BINARY_NAME);
  fs.copyFileSync(binary, binaryTarget);
  fs.chmodSync(binaryTarget, BINARY_MODE);
  entries.push({ name: `./${BINARY_NAME}`, type: '0', mode: BINARY_MODE, data: fs.readFileSync(binaryTarget) });

  for (const file of RELEASE_FILES) {
    const sourcePath = path.join(repo, file.source);
    if (!fs.existsSync(sourcePath)) throw new Error(`missing release file: ${file.source}`);
    const targetPath = path.join(stagingDir, file.target);
    mkdirp(path.dirname(targetPath));
    fs.copyFileSync(sourcePath, targetPath);
    fs.chmodSync(targetPath, file.mode);
    const data = fs.readFileSync(targetPath);
    if (sha256(data) !== sha256File(sourcePath)) throw new Error(`copy corrupted: ${file.target}`);
    entries.push({ name: `./${file.target}`, type: '0', mode: file.mode, data });
  }

  // The staging tree must contain exactly the release contents -- a stray file
  // here would silently ship in the tarball.
  const expected = new Set([
    BINARY_NAME,
    ...RELEASE_FILES.map((file) => file.target),
    ...RELEASE_FILES.filter((file) => file.target.includes('/')).map((file) => `${file.target.split('/')[0]}`),
  ]);
  const staged = walk(stagingDir).filter((entry) => entry.type === 'dir' || entry.type === 'file');
  for (const entry of staged) {
    if (!expected.has(entry.rel)) throw new Error(`unexpected staged entry: ${entry.rel}`);
  }
  for (const needed of expected) {
    if (!staged.some((entry) => entry.rel === needed)) throw new Error(`missing staged entry: ${needed}`);
  }

  // Fixed byte order, not locale-dependent collation: this is what makes the
  // tar stream identical across hosts.
  entries.sort((left, right) => Buffer.compare(Buffer.from(left.name), Buffer.from(right.name)));

  return { stagingDir, entries };
}

function writeArchive({ entries, mtime, archivePath }) {
  const tar = buildTar(entries, mtime);
  const gz = gzipDeterministic(tar);
  const temporary = `${archivePath}.tmp`;
  fs.writeFileSync(temporary, gz);
  fs.renameSync(temporary, archivePath);
  const digest = sha256(gz);
  fs.writeFileSync(`${archivePath}.sha256`, `${digest}  ${path.basename(archivePath)}\n`);
  return { digest, size: gz.length };
}

/* ------------------------------------------------------------- verify */

function expectedMembers() {
  return new Set([
    './',
    './docs/',
    `./${BINARY_NAME}`,
    ...RELEASE_FILES.map((file) => `./${file.target}`),
  ]);
}

/** Parse a sha256sum/shasum checksum file. */
function readChecksumFile(checksumPath) {
  if (!fs.existsSync(checksumPath)) throw new Error(`missing checksum file: ${checksumPath}`);
  const text = fs.readFileSync(checksumPath, 'utf8').trim();
  const match = /^([0-9a-f]{64})\s+\*?(.+)$/.exec(text);
  if (!match) throw new Error(`malformed checksum file: ${text}`);
  return { digest: match[1], fileName: path.basename(match[2].trim()) };
}

function canExecuteDirect(target) {
  if (targetOs(target) === 'linux') return process.platform === 'linux' && archMatchesHost(target);
  // macOS can run both arm64 and x86_64 binaries on Apple silicon (Rosetta 2).
  if (targetOs(target) === 'darwin') return process.platform === 'darwin';
  return false;
}

function runArchiveBinaryVersion({ target, binaryDir, version, runImage }) {
  const expected = `ferrobase version ${version}`;
  if (canExecuteDirect(target)) {
    const binary = path.join(binaryDir, BINARY_NAME);
    const result = capture(binary, ['--version']);
    const ok = result.status === 0 && result.stdout.trim() === expected;
    return {
      ok,
      mode: 'native',
      output: (result.stdout || result.stderr).trim(),
      detail: ok ? `native run printed "${expected}"` : `native run exited ${result.status} with "${(result.stdout || result.stderr).trim()}"`,
    };
  }
  if (!runImage) {
    return {
      ok: false,
      mode: 'docker',
      output: '',
      detail: `host ${process.platform}/${process.arch} cannot execute ${target}; pass --run-image to verify in a container`,
    };
  }
  const args = ['run', '--rm'];
  if (targetPlatform(target)) args.push('--platform', targetPlatform(target));
  args.push('-v', `${binaryDir}:/pkg:ro`, '--entrypoint', `/pkg/${BINARY_NAME}`, runImage, '--version');
  const result = capture('docker', args);
  const ok = result.status === 0 && result.stdout.trim() === expected;
  return {
    ok,
    mode: 'docker',
    output: (result.stdout || result.stderr).trim(),
    detail: ok ? `docker run in ${runImage} printed "${expected}"` : `docker run in ${runImage} failed: ${(result.stdout || result.stderr).trim()}`,
  };
}

function verifyArchive({ repo, dist, target, version, runImage }) {
  const base = archiveBase(version, target);
  const archivePath = path.join(dist, `${base}.tar.gz`);
  const checksumPath = `${archivePath}.sha256`;
  if (!fs.existsSync(archivePath)) throw new Error(`missing archive: ${archivePath}`);

  const archive = fs.readFileSync(archivePath);
  if (archive.length < 18 || archive[0] !== 0x1f || archive[1] !== 0x8b || archive[2] !== 0x08) {
    throw new Error(`not a gzip stream: ${archivePath}`);
  }
  const digest = sha256(archive);
  const checksum = readChecksumFile(checksumPath);
  if (checksum.digest !== digest) throw new Error(`checksum mismatch: ${checksumPath} says ${checksum.digest}, archive is ${digest}`);
  if (checksum.fileName !== path.basename(archivePath)) {
    throw new Error(`checksum file names ${checksum.fileName}, expected ${path.basename(archivePath)}`);
  }

  const listing = capture('tar', ['-tzf', archivePath]);
  if (listing.status !== 0) throw new Error(`tar -tzf failed: ${listing.stderr.trim()}`);
  const members = listing.stdout.split('\n').filter(Boolean);
  const expected = expectedMembers();
  for (const member of members) {
    if (member.startsWith('/') || member.split('/').includes('..')) throw new Error(`unsafe tar member: ${member}`);
    if (!expected.has(member)) throw new Error(`unexpected tar member: ${member}`);
  }
  for (const member of expected) {
    if (!members.includes(member)) throw new Error(`missing tar member: ${member}`);
  }

  const extractDir = path.join(dist, `.verify-${target}`);
  rmrf(extractDir);
  mkdirp(extractDir);
  try {
    run('tar', ['-xzf', archivePath, '-C', extractDir]);
    for (const file of RELEASE_FILES) {
      const extracted = path.join(extractDir, file.target);
      if (!fs.existsSync(extracted)) throw new Error(`archive is missing ${file.target}`);
      const sourcePath = path.join(repo, file.source);
      if (!fs.existsSync(sourcePath)) throw new Error(`repo is missing ${file.source}`);
      if (sha256File(extracted) !== sha256File(sourcePath)) {
        throw new Error(`archive ${file.target} does not match ${file.source} in this checkout`);
      }
    }
    const extractedBinary = path.join(extractDir, BINARY_NAME);
    const stat = fs.lstatSync(extractedBinary);
    if (!stat.isFile()) throw new Error(`archive ${BINARY_NAME} is not a regular file`);
    if ((stat.mode & 0o777) !== BINARY_MODE) throw new Error(`archive ${BINARY_NAME} mode is ${(stat.mode & 0o777).toString(8)}, expected ${BINARY_MODE.toString(8)}`);
    if (stat.size === 0) throw new Error(`archive ${BINARY_NAME} is empty`);
    for (const entry of walk(extractDir)) {
      if (entry.type === 'symlink') throw new Error(`archive contains symlink: ${entry.rel}`);
    }
    const versionRun = runArchiveBinaryVersion({ target, binaryDir: extractDir, version, runImage });
    return {
      archivePath,
      size: archive.length,
      digest,
      versionRun,
      members,
    };
  } finally {
    rmrf(extractDir);
  }
}

/* ---------------------------------------------------------------- main */

function main() {
  const { values } = parseArgs({
    options: {
      target: { type: 'string', multiple: true, default: [] },
      dist: { type: 'string' },
      version: { type: 'string' },
      'verify-only': { type: 'boolean', default: false },
      'skip-build': { type: 'boolean', default: false },
      'target-dir': { type: 'string' },
      'docker-image': { type: 'string' },
      'docker-platform': { type: 'string' },
      'docker-prepare': { type: 'string' },
      'docker-target-volume': { type: 'string', default: 'ferrobase-release-target' },
      'run-image': { type: 'string', default: 'debian:bookworm-slim' },
      'cargo-registry-volume': { type: 'string', default: 'ferrobase-release-cargo-registry' },
      'cargo-registry-mount': { type: 'string' },
      'keep-staging': { type: 'boolean', default: false },
      json: { type: 'boolean', default: false },
      help: { type: 'boolean', short: 'h', default: false },
    },
    strict: true,
    allowPositionals: false,
  });

  if (values.help) {
    process.stdout.write(HELP);
    return;
  }

  const repo = DEFAULT_REPO;
  const dist = path.resolve(values.dist ?? path.join(repo, 'dist'));
  const targetDir = path.resolve(values['target-dir'] ?? path.join(repo, 'target'));
  const targets = values.target.length > 0 ? values.target : TARGETS;
  for (const target of targets) {
    if (!TARGETS.includes(target)) {
      throw new Error(`unknown target ${target}; expected one of ${TARGETS.join(', ')}`);
    }
  }
  const verifyOnly = values['verify-only'];
  const skipBuild = values['skip-build'] || verifyOnly;
  const mtime = Number.parseInt(process.env.SOURCE_DATE_EPOCH ?? String(DEFAULT_MTIME), 10);
  if (!Number.isFinite(mtime) || mtime < 0) throw new Error(`invalid SOURCE_DATE_EPOCH: ${process.env.SOURCE_DATE_EPOCH}`);

  const version = resolveVersion(repo, values.version);
  log(`ferrobase release packaging: version ${version}`);
  log(`repo: ${repo}`);
  log(`dist: ${dist}`);
  log(`targets: ${targets.join(', ')}`);
  if (verifyOnly) log('mode: verify-only (no build, no repackaging)');

  mkdirp(dist);
  const results = [];

  for (const target of targets) {
    log(`\n=== ${target}`);
    const result = {
      target,
      build: 'skipped',
      status: 'BLOCKED',
      reason: null,
      archive: null,
      size: null,
      sha256: null,
      versionOutput: null,
      versionCheck: 'not-run',
      verification: null,
    };
    try {
      let buildMode = 'skipped';
      if (!skipBuild) {
        const native = osMatchesHost(target) && (targetOs(target) === 'darwin' || archMatchesHost(target));
        if (native) {
          buildMode = 'native';
          buildNative({ target, repo, targetDir });
        } else if (values['docker-image']) {
          buildMode = 'docker';
          buildInDocker({
            target,
            repo,
            targetDir,
            image: values['docker-image'],
            platform: values['docker-platform'],
            prepare: values['docker-prepare'],
            registryVolume: values['cargo-registry-volume'],
            registryMount: values['cargo-registry-mount'] ? path.resolve(values['cargo-registry-mount']) : null,
            targetVolume: values['docker-target-volume'],
          });
        } else {
          throw new Error(
            `host ${process.platform}/${process.arch} cannot build ${target} natively and no --docker-image was given`,
          );
        }
      } else {
        buildMode = fs.existsSync(path.join(targetDir, target, 'release', BINARY_NAME)) ? 'reused' : 'skipped';
      }
      result.build = buildMode;

      let archivePath;
      if (verifyOnly) {
        archivePath = path.join(dist, `${archiveBase(version, target)}.tar.gz`);
      } else {
        const staged = stageRelease({ repo, targetDir, target, version, dist });
        archivePath = path.join(dist, `${archiveBase(version, target)}.tar.gz`);
        const written = writeArchive({ entries: staged.entries, mtime, archivePath });
        log(`wrote ${path.relative(repo, archivePath)} (${formatSize(written.size)}, sha256 ${written.digest})`);
        if (!values['keep-staging']) rmrf(staged.stagingDir);
      }

      const verified = verifyArchive({ repo, dist, target, version, runImage: values['run-image'] });
      result.archive = archivePath;
      result.size = verified.size;
      result.sha256 = verified.digest;
      result.versionOutput = verified.versionRun.output;
      result.versionCheck = verified.versionRun.ok ? 'PASS' : 'FAIL';
      result.verification = verified.versionRun.detail;
      if (!verified.versionRun.ok) throw new Error(verified.versionRun.detail);
      result.status = 'PASS';
      log(`PASS ${target}: ${formatSize(verified.size)}, sha256 ${verified.digest}, ${verified.versionRun.detail}`);
    } catch (error) {
      result.status = 'BLOCKED';
      result.reason = error instanceof Error ? error.message : String(error);
      log(`BLOCKED ${target}: ${result.reason}`);
    }
    results.push(result);
  }

  log('\n=== release matrix');
  const header = ['target', 'status', 'build', 'size', 'sha256', '--version'];
  const rows = results.map((result) => [
    result.target,
    result.status,
    result.build,
    result.size === null ? '-' : formatSize(result.size),
    result.sha256 === null ? '-' : `${result.sha256.slice(0, 12)}...`,
    result.versionCheck,
  ]);
  const widths = header.map((title, index) => Math.max(title.length, ...rows.map((row) => row[index].length)));
  const formatRow = (row) => row.map((cell, index) => cell.padEnd(widths[index])).join('  ');
  log(formatRow(header));
  log(formatRow(widths.map((width) => '-'.repeat(width))));
  for (const row of rows) log(formatRow(row));

  const blocked = results.filter((result) => result.status !== 'PASS');
  if (blocked.length > 0) {
    log('\n=== blocked targets');
    for (const result of blocked) log(`${result.target}: ${result.reason}`);
  }

  if (values.json) {
    process.stdout.write(
      `${JSON.stringify(
        {
          version,
          dist,
          targets: results,
          blockers: blocked.map((result) => ({ target: result.target, reason: result.reason })),
        },
        null,
        2,
      )}\n`,
    );
  }

  if (blocked.length > 0) process.exitCode = 1;
}

function formatSize(bytes) {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(bytes / 1024).toFixed(1)} KiB`;
}

try {
  main();
} catch (error) {
  process.stderr.write(`error: ${error instanceof Error ? error.message : error}\n`);
  process.exitCode = 1;
}