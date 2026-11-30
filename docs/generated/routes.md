# HTTP route inventory

Best-effort extraction from `apis/*.go`. Paths use PocketBase's
`{param}` placeholders; the Go source location is included for review.

Total: **58** registrations.

| # | Method | Path | Go source | Rust status |
|---:|---|---|---|---|
| 1 | `GET` | `/_/{path...}` | `serve.go:84` | ☐ TODO |
| 2 | `GET` | `/api/backups` | `backup.go:19` | ☐ TODO |
| 3 | `POST` | `/api/backups` | `backup.go:20` | ☐ TODO |
| 4 | `POST` | `/api/backups/upload` | `backup.go:21` | ☐ TODO |
| 5 | `DELETE` | `/api/backups/{key}` | `backup.go:23` | ☐ TODO |
| 6 | `GET` | `/api/backups/{key}` | `backup.go:22` | ☐ TODO |
| 7 | `POST` | `/api/backups/{key}/restore` | `backup.go:24` | ☐ TODO |
| 8 | `POST` | `/api/batch` | `batch.go:28` | ☐ TODO |
| 9 | `GET` | `/api/collections` | `collection.go:20` | ☐ TODO |
| 10 | `POST` | `/api/collections` | `collection.go:21` | ☐ TODO |
| 11 | `PUT` | `/api/collections/import` | `collection.go:26` | ☐ TODO |
| 12 | `POST` | `/api/collections/meta/dry-run-view` | `collection.go:31` | ☐ TODO |
| 13 | `GET` | `/api/collections/meta/oauth2-providers` | `collection.go:30` | ☐ TODO |
| 14 | `GET` | `/api/collections/meta/scaffolds` | `collection.go:27` | ☐ TODO |
| 15 | `DELETE` | `/api/collections/{collection}` | `collection.go:24` | ☐ TODO |
| 16 | `GET` | `/api/collections/{collection}` | `collection.go:22` | ☐ TODO |
| 17 | `PATCH` | `/api/collections/{collection}` | `collection.go:23` | ☐ TODO |
| 18 | `GET` | `/api/collections/{collection}/auth-methods` | `record_auth.go:22` | ☐ TODO |
| 19 | `POST` | `/api/collections/{collection}/auth-refresh` | `record_auth.go:26` | ☐ TODO |
| 20 | `POST` | `/api/collections/{collection}/auth-with-oauth2` | `record_auth.go:35` | ☐ TODO |
| 21 | `POST` | `/api/collections/{collection}/auth-with-otp` | `record_auth.go:42` | ☐ TODO |
| 22 | `POST` | `/api/collections/{collection}/auth-with-password` | `record_auth.go:31` | ☐ TODO |
| 23 | `POST` | `/api/collections/{collection}/confirm-email-change` | `record_auth.go:64` | ☐ TODO |
| 24 | `POST` | `/api/collections/{collection}/confirm-password-reset` | `record_auth.go:49` | ☐ TODO |
| 25 | `POST` | `/api/collections/{collection}/confirm-verification` | `record_auth.go:56` | ☐ TODO |
| 26 | `POST` | `/api/collections/{collection}/impersonate/{id}` | `record_auth.go:68` | ☐ TODO |
| 27 | `GET` | `/api/collections/{collection}/records` | `record_crud.go:29` | ☐ TODO |
| 28 | `POST` | `/api/collections/{collection}/records` | `record_crud.go:31` | ☐ TODO |
| 29 | `DELETE` | `/api/collections/{collection}/records/{id}` | `record_crud.go:33` | ☐ TODO |
| 30 | `GET` | `/api/collections/{collection}/records/{id}` | `record_crud.go:30` | ☐ TODO |
| 31 | `PATCH` | `/api/collections/{collection}/records/{id}` | `record_crud.go:32` | ☐ TODO |
| 32 | `POST` | `/api/collections/{collection}/request-email-change` | `record_auth.go:60` | ☐ TODO |
| 33 | `POST` | `/api/collections/{collection}/request-otp` | `record_auth.go:39` | ☐ TODO |
| 34 | `POST` | `/api/collections/{collection}/request-password-reset` | `record_auth.go:46` | ☐ TODO |
| 35 | `POST` | `/api/collections/{collection}/request-verification` | `record_auth.go:53` | ☐ TODO |
| 36 | `DELETE` | `/api/collections/{collection}/truncate` | `collection.go:25` | ☐ TODO |
| 37 | `GET` | `/api/crons` | `cron.go:17` | ☐ TODO |
| 38 | `POST` | `/api/crons/{id}` | `cron.go:18` | ☐ TODO |
| 39 | `POST` | `/api/files/token` | `file.go:44` | ☐ TODO |
| 40 | `GET` | `/api/files/{collection}/{recordId}/{filename}` | `file.go:45` | ☐ TODO |
| 41 | `GET` | `/api/health` | `health.go:14` | ☐ TODO |
| 42 | `DELETE` | `/api/logs` | `logs.go:20` | ☐ TODO |
| 43 | `GET` | `/api/logs` | `logs.go:19` | ☐ TODO |
| 44 | `GET` | `/api/logs/stats` | `logs.go:21` | ☐ TODO |
| 45 | `GET` | `/api/logs/{id}` | `logs.go:22` | ☐ TODO |
| 46 | `GET` | `/api/oauth2-redirect` | `record_auth.go:12` | ☐ TODO |
| 47 | `POST` | `/api/oauth2-redirect` | `record_auth.go:16` | ☐ TODO |
| 48 | `GET` | `/api/realtime` | `realtime.go:45` | ☐ TODO |
| 49 | `POST` | `/api/realtime` | `realtime.go:46` | ☐ TODO |
| 50 | `GET` | `/api/settings` | `settings.go:15` | ☐ TODO |
| 51 | `PATCH` | `/api/settings` | `settings.go:16` | ☐ TODO |
| 52 | `POST` | `/api/settings/apple/generate-client-secret` | `settings.go:21` | ☐ TODO |
| 53 | `POST` | `/api/settings/test/email` | `settings.go:18` | ☐ TODO |
| 54 | `POST` | `/api/settings/test/s3` | `settings.go:17` | ☐ TODO |
| 55 | `POST` | `/api/sql` | `sql.go:24` | ☐ TODO |
| 56 | `GET` | `/extensions.js` | `extensions.go:55` | ☐ TODO |
| 57 | `GET` | `/extensions/` | `extensions.go:49` | ☐ TODO |
| 58 | `GET` | `/files/{path...}` | `base.go:109` | ☐ TODO |
