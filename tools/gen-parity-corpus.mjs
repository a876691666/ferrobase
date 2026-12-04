#!/usr/bin/env node
// Generates docs/parity-corpus.md from examples/pb-corpus/manifest.json and the
// `// id: <manifest id>` markers in the scenario sources.
//
// The manifest is the source of truth for provenance (repo/commit/license) and
// status; the sources are the source of truth for "this scenario actually
// exists and runs". A mismatch is printed as a warning and the row is marked
// `missing` rather than silently dropped.
import { readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs';
import { join, relative } from 'node:path';

const root = new URL('..', import.meta.url).pathname;
const manifestPath = join(root, 'examples/pb-corpus/manifest.json');
const scenariosRoot = join(root, 'examples/pb-corpus/src/scenarios');
const outPath = join(root, 'docs/parity-corpus.md');

const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
const entries = manifest.entries ?? [];

function* walk(dir) {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) yield* walk(path);
    else if (name.endsWith('.rs')) yield path;
  }
}

const implemented = new Set();
for (const file of walk(scenariosRoot)) {
  const text = readFileSync(file, 'utf8');
  // The marker may carry a trailing note (`// id: files-002 (…note…)`), which
  // `tests/corpus_meta.rs` also accepts via `contains("// id: <id>")`; anchoring
  // at `$` would silently report those rows as missing.
  for (const match of text.matchAll(/^\s*\/\/\s*id:\s*([A-Za-z0-9-]+)/gm)) {
    implemented.add(match[1]);
  }
}

const groups = new Map();
const missing = [];
for (const entry of entries) {
  const group = entry.group ?? 'ungrouped';
  if (!groups.has(group)) groups.set(group, []);
  const hasScenario = entry.status === 'aligned' ? implemented.has(entry.id) : true;
  if (!hasScenario) missing.push(entry.id);
  groups.get(group).push({ ...entry, hasScenario });
}


// The 88 PocketBase v0.42.3 AppHooks methods (`core/app.go`). Used to render the
// slot-coverage matrix: a slot is "covered" when a manifest row names it.
const HOOK_SLOTS = [
  "OnBackupCreate",
  "OnBackupRestore",
  "OnBatchRequest",
  "OnBootstrap",
  "OnBootstrapClear",
  "OnCollectionAfterCreateError",
  "OnCollectionAfterCreateSuccess",
  "OnCollectionAfterDeleteError",
  "OnCollectionAfterDeleteSuccess",
  "OnCollectionAfterUpdateError",
  "OnCollectionAfterUpdateSuccess",
  "OnCollectionCreate",
  "OnCollectionCreateExecute",
  "OnCollectionCreateRequest",
  "OnCollectionDelete",
  "OnCollectionDeleteExecute",
  "OnCollectionDeleteRequest",
  "OnCollectionUpdate",
  "OnCollectionUpdateExecute",
  "OnCollectionUpdateRequest",
  "OnCollectionValidate",
  "OnCollectionViewRequest",
  "OnCollectionsImportRequest",
  "OnCollectionsListRequest",
  "OnFileDownloadRequest",
  "OnFileTokenRequest",
  "OnMailerRecordAuthAlertSend",
  "OnMailerRecordEmailChangeSend",
  "OnMailerRecordOTPSend",
  "OnMailerRecordPasswordResetSend",
  "OnMailerRecordVerificationSend",
  "OnMailerSend",
  "OnModelAfterCreateError",
  "OnModelAfterCreateSuccess",
  "OnModelAfterDeleteError",
  "OnModelAfterDeleteSuccess",
  "OnModelAfterUpdateError",
  "OnModelAfterUpdateSuccess",
  "OnModelCreate",
  "OnModelCreateExecute",
  "OnModelDelete",
  "OnModelDeleteExecute",
  "OnModelUpdate",
  "OnModelUpdateExecute",
  "OnModelValidate",
  "OnRealtimeConnectRequest",
  "OnRealtimeMessageSend",
  "OnRealtimeSubscribeRequest",
  "OnRecordAfterCreateError",
  "OnRecordAfterCreateSuccess",
  "OnRecordAfterDeleteError",
  "OnRecordAfterDeleteSuccess",
  "OnRecordAfterUpdateError",
  "OnRecordAfterUpdateSuccess",
  "OnRecordAuthRefreshRequest",
  "OnRecordAuthRequest",
  "OnRecordAuthWithOAuth2Request",
  "OnRecordAuthWithOTPRequest",
  "OnRecordAuthWithPasswordRequest",
  "OnRecordConfirmEmailChangeRequest",
  "OnRecordConfirmPasswordResetRequest",
  "OnRecordConfirmVerificationRequest",
  "OnRecordCreate",
  "OnRecordCreateExecute",
  "OnRecordCreateRequest",
  "OnRecordDelete",
  "OnRecordDeleteExecute",
  "OnRecordDeleteQuery",
  "OnRecordDeleteRequest",
  "OnRecordEnrich",
  "OnRecordRequestEmailChangeRequest",
  "OnRecordRequestOTPRequest",
  "OnRecordRequestPasswordResetRequest",
  "OnRecordRequestVerificationRequest",
  "OnRecordUpdate",
  "OnRecordUpdateExecute",
  "OnRecordUpdateQuery",
  "OnRecordUpdateRequest",
  "OnRecordValidate",
  "OnRecordViewQuery",
  "OnRecordViewRequest",
  "OnRecordsListQuery",
  "OnRecordsListRequest",
  "OnServe",
  "OnSettingsListRequest",
  "OnSettingsReload",
  "OnSettingsUpdateRequest",
  "OnTerminate"
];

function hookOf(row) {
  const text = (row.pb_api || '') + ' ' + (row.title || '');
  const matches = HOOK_SLOTS.filter((slot) => new RegExp('\\b' + slot + '\\b').test(text));
  // Prefer the most specific name (`OnRecordUpdateExecute` over `OnRecordUpdate`).
  return matches.sort((a, b) => b.length - a.length)[0] || null;
}

const statusOrder = ['aligned', 'boundary', 'product-boundary', 'implement-API'];
const lines = [];
lines.push('# Parity corpus — GitHub PocketBase extensions, runnable in Ferrobase');
lines.push('');
lines.push('Generated by `npm run corpus:matrix` from `examples/pb-corpus/manifest.json` and');
lines.push('the `// id:` markers in `examples/pb-corpus/src/scenarios/`. Do not edit by hand.');
lines.push('');
lines.push('Every `aligned` row is a `#[tokio::test]` in `examples/pb-corpus`; run them with');
lines.push('`cargo test -p pb-corpus`. `implement-API` rows name the missing Ferrobase API and');
lines.push('the PocketBase reference; `boundary` rows are `pb_hooks/*.js` examples mapped to');
lines.push('the equivalent Rust hook (the JavaScript runtime itself stays out of scope, ADR 0007).');
lines.push('');

let total = entries.length;
let aligned = entries.filter((e) => e.status === 'aligned').length;
let boundary = entries.filter((e) => e.status === 'boundary').length;
let unsupported = entries.filter((e) => e.status === 'implement-API' || e.status === 'product-boundary').length;
lines.push(`**${total} scenarios** — ${aligned} aligned, ${boundary} boundary, ${unsupported} implement-API/product-boundary.`);
lines.push('');
lines.push('| Group | Total | aligned | boundary | product-boundary | implement-API |');
lines.push('| --- | ---: | ---: | ---: | ---: |');
for (const group of [...groups.keys()].sort()) {
  const rows = groups.get(group);
  const count = (status) => rows.filter((r) => r.status === status).length;
  lines.push(`| ${group} | ${rows.length} | ${count('aligned')} | ${count('boundary')} | ${count('product-boundary')} | ${count('implement-API')} |`);
}
lines.push('');

lines.push('## AppHooks slot coverage');
lines.push('');
lines.push('One row per PocketBase v0.42.3 `AppHooks` method. `ecosystem` counts GitHub');
lines.push('projects, `spec` counts rows derived from the PocketBase source; every slot needs');
lines.push('at least one `spec` row with runnable code.');
lines.push('');
lines.push('| slot | ecosystem | spec | aligned rows | status |');
lines.push('| --- | ---: | ---: | ---: | --- |');
const slotRows = HOOK_SLOTS.map((slot) => {
  const rows = entries.filter((row) => hookOf(row) === slot);
  const ecosystem = rows.filter((r) => r.provenance === 'ecosystem').length;
  const spec = rows.filter((r) => r.provenance === 'spec').length;
  const aligned = rows.filter((r) => r.status === 'aligned').length;
  const status = spec === 0 ? 'spec-gap' : (aligned > 0 ? 'covered' : 'pending');
  return { slot, ecosystem, spec, aligned, status };
});
for (const row of slotRows) {
  lines.push(`| ${row.slot} | ${row.ecosystem} | ${row.spec} | ${row.aligned} | ${row.status} |`);
}
lines.push('');
const gaps = slotRows.filter((row) => row.status === 'spec-gap').map((row) => row.slot);
if (gaps.length > 0) {
  lines.push(`Slots without a spec row: ${gaps.join(', ')}`);
  lines.push('');
}

for (const group of [...groups.keys()].sort()) {
  lines.push(`## ${group}`);
  lines.push('');
  lines.push('| id | provenance | status | source | PocketBase API | Ferrobase equivalent |');
  lines.push('| --- | --- | --- | --- | --- | --- |');
  for (const row of groups.get(group).sort((a, b) => statusOrder.indexOf(a.status) - statusOrder.indexOf(b.status) || a.id.localeCompare(b.id))) {
    const source = row.source ?? {};
    const link = source.url ? `[${source.repo}](${source.url})` : (source.repo ?? '—');
    const license = source.license ? ` (${source.license})` : '';
    const status = row.hasScenario === false ? 'aligned (missing)' : row.status;
    lines.push(`| ${row.id} | ${row.provenance ?? '—'} | ${status} | ${link}${license} | ${cell(row.pb_api)} | ${cell(row.ferrobase_api)} |`);
  }
  lines.push('');
}

if (missing.length > 0) {
  lines.push('## Missing scenarios');
  lines.push('');
  lines.push('Manifest rows marked `aligned` without a matching `// id:` marker:');
  lines.push('');
  for (const id of missing) lines.push(`- ${id}`);
  lines.push('');
  console.warn(`warning: ${missing.length} aligned row(s) have no scenario marker: ${missing.join(', ')}`);
}

function cell(value) {
  return String(value ?? '—').replaceAll('|', '\\|').replaceAll('\n', ' ');
}

writeFileSync(outPath, lines.join('\n'));
console.log(`wrote ${relative(root, outPath)}: ${total} scenarios (${aligned} aligned, ${boundary} boundary, ${unsupported} implement-API/product-boundary)`);
