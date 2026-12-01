# Independent compatibility audits

These audits were run by separate adversarial reviewers against PocketBase
v0.42.3 (`022d53e`) and Ferrobase, each on fresh isolated data directories.
They did **not** use the repository's compat suite, goldens or docs as proof;
every finding was reproduced against the live Go oracle.

| Module | Score | Report |
|---|---:|---|
| Records / collections / query | 58 / 100 | [records.md](records.md) |
| Auth / security | 45 / 100 | [auth.md](auth.md) |
| Realtime | 78 / 100 | [realtime.md](realtime.md) |
| Files / S3 | 73 / 100 | [files.md](files.md) |
| Admin / settings / backups | 58 / 100 | [admin.md](admin.md) |
| Ops / data dir / CLI | 58 / 100 | [ops.md](ops.md) |
| Test integrity | 72 / 100 | [integrity.md](integrity.md) |

The curated differential result advertised when these audits ran (`140/140`,
now **537/537** — see [after.md](after.md)) is reproducible but is a curated
checklist; the independent integrity audit's 92 cross-module probes passed
69/92 (75%). Treat the "before fixes" score as roughly **60–65 / 100** overall.

Fix branches are merged separately; rerun the audit probes after they land.

## Security review

Unlike the compatibility audits above, [security-review.md](security-review.md)
reviews the *attack surface* — authentication and sessions, authorization and
rules, file uploads and storage, S3 signing, SSRF, CORS/headers, rate limits,
secret storage, backup-restore safety and TLS/CLI defaults — with `file:line`
citations and live probes, and records which high/critical findings were fixed
with regression tests. Current state: **no open high/critical issue**; one high
finding (unbounded lazy thumbnail generation) is fixed in
`crates/ferrobase-api/src/files.rs`, and the remaining low/info items are
documented there with concrete proposals.

## Implementation alignment

[low-level-alignment.md](low-level-alignment.md) compares every functional
low-level PocketBase implementation/dependency with the Rust equivalent:
SQL engine and query builder, filter parser, schema/records, auth/crypto,
files/S3/thumbnails, realtime, mail, cron/backup/logs/settings, TLS/ACME and
CLI/migrations. It classifies each row as equivalent, direct replacement,
custom reimplementation or missing, and lists the observable risks. The dbx
query-layer design that follows from it is in
[`rfc/0001-dbx-layer.md`](../rfc/0001-dbx-layer.md).

## Release drills

- [backup-restore.md](backup-restore.md) — dated backup/restore and
  disaster-recovery drill (clean-directory and API restore, kill -9, SQLite
  lock contention, truncated archive, S3/SMTP outage, 1-minute cron), with
  RPO/RTO and 72/72 checks passing.
- [soak.md](soak.md) — soak harness, measured smoke runs and the 72-hour
  runbook/acceptance gates. The 72-hour run itself is still pending wall-clock
  execution.
