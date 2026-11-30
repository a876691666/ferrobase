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

The advertised `140/140` differential result is reproducible but is a curated
checklist; the independent integrity audit's 92 cross-module probes passed
69/92 (75%). Treat the "before fixes" score as roughly **60–65 / 100** overall.

Fix branches are merged separately; rerun the audit probes after they land.
