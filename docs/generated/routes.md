# HTTP route inventory

Best-effort extraction from `apis/*.go`. Paths use PocketBase's
`{param}` placeholders; the Go source location is included for review.

Status reflects the current router plus the differential/Playwright evidence;
`❌` means the route is intentionally absent.

Total: **58** registrations.

| # | Method | Path | Go source | Rust status |
|---:|---|---|---|---|
| 1 | `GET` | `/_/{path...}` | `serve.go:84` | ✅ |
| 2 | `GET` | `/api/backups` | `backup.go:19` | ✅ |
| 3 | `POST` | `/api/backups` | `backup.go:20` | ✅ |
| 4 | `POST` | `/api/backups/upload` | `backup.go:21` | ✅ |
| 5 | `DELETE` | `/api/backups/{key}` | `backup.go:23` | ✅ |
| 6 | `GET` | `/api/backups/{key}` | `backup.go:22` | ✅ |
| 7 | `POST` | `/api/backups/{key}/restore` | `backup.go:24` | ✅ |
| 8 | `POST` | `/api/batch` | `batch.go:28` | ✅ |
| 9 | `GET` | `/api/collections` | `collection.go:20` | ✅ |
| 10 | `POST` | `/api/collections` | `collection.go:21` | ✅ |
| 11 | `PUT` | `/api/collections/import` | `collection.go:26` | ✅ |
| 12 | `POST` | `/api/collections/meta/dry-run-view` | `collection.go:31` | ✅ |
| 13 | `GET` | `/api/collections/meta/oauth2-providers` | `collection.go:30` | ✅ |
| 14 | `GET` | `/api/collections/meta/scaffolds` | `collection.go:27` | ✅ |
| 15 | `DELETE` | `/api/collections/{collection}` | `collection.go:24` | ✅ |
| 16 | `GET` | `/api/collections/{collection}` | `collection.go:22` | ✅ |
| 17 | `PATCH` | `/api/collections/{collection}` | `collection.go:23` | ✅ |
| 18 | `GET` | `/api/collections/{collection}/auth-methods` | `record_auth.go:22` | ✅ |
| 19 | `POST` | `/api/collections/{collection}/auth-refresh` | `record_auth.go:26` | ✅ |
| 20 | `POST` | `/api/collections/{collection}/auth-with-oauth2` | `record_auth.go:35` | ✅ |
| 21 | `POST` | `/api/collections/{collection}/auth-with-otp` | `record_auth.go:42` | ✅ |
| 22 | `POST` | `/api/collections/{collection}/auth-with-password` | `record_auth.go:31` | ✅ |
| 23 | `POST` | `/api/collections/{collection}/confirm-email-change` | `record_auth.go:64` | ✅ |
| 24 | `POST` | `/api/collections/{collection}/confirm-password-reset` | `record_auth.go:49` | ✅ |
| 25 | `POST` | `/api/collections/{collection}/confirm-verification` | `record_auth.go:56` | ✅ |
| 26 | `POST` | `/api/collections/{collection}/impersonate/{id}` | `record_auth.go:68` | ✅ |
| 27 | `GET` | `/api/collections/{collection}/records` | `record_crud.go:29` | ✅ |
| 28 | `POST` | `/api/collections/{collection}/records` | `record_crud.go:31` | ✅ |
| 29 | `DELETE` | `/api/collections/{collection}/records/{id}` | `record_crud.go:33` | ✅ |
| 30 | `GET` | `/api/collections/{collection}/records/{id}` | `record_crud.go:30` | ✅ |
| 31 | `PATCH` | `/api/collections/{collection}/records/{id}` | `record_crud.go:32` | ✅ |
| 32 | `POST` | `/api/collections/{collection}/request-email-change` | `record_auth.go:60` | ✅ |
| 33 | `POST` | `/api/collections/{collection}/request-otp` | `record_auth.go:39` | ✅ |
| 34 | `POST` | `/api/collections/{collection}/request-password-reset` | `record_auth.go:46` | ✅ |
| 35 | `POST` | `/api/collections/{collection}/request-verification` | `record_auth.go:53` | ✅ |
| 36 | `DELETE` | `/api/collections/{collection}/truncate` | `collection.go:25` | ✅ |
| 37 | `GET` | `/api/crons` | `cron.go:17` | ✅ |
| 38 | `POST` | `/api/crons/{id}` | `cron.go:18` | ✅ |
| 39 | `POST` | `/api/files/token` | `file.go:44` | ✅ |
| 40 | `GET` | `/api/files/{collection}/{recordId}/{filename}` | `file.go:45` | ✅ |
| 41 | `GET` | `/api/health` | `health.go:14` | ✅ |
| 42 | `DELETE` | `/api/logs` | `logs.go:20` | ✅ |
| 43 | `GET` | `/api/logs` | `logs.go:19` | ✅ |
| 44 | `GET` | `/api/logs/stats` | `logs.go:21` | ✅ |
| 45 | `GET` | `/api/logs/{id}` | `logs.go:22` | ✅ |
| 46 | `GET` | `/api/oauth2-redirect` | `record_auth.go:12` | ✅ |
| 47 | `POST` | `/api/oauth2-redirect` | `record_auth.go:16` | ✅ |
| 48 | `GET` | `/api/realtime` | `realtime.go:45` | ✅ |
| 49 | `POST` | `/api/realtime` | `realtime.go:46` | ✅ |
| 50 | `GET` | `/api/settings` | `settings.go:15` | ✅ |
| 51 | `PATCH` | `/api/settings` | `settings.go:16` | ✅ |
| 52 | `POST` | `/api/settings/apple/generate-client-secret` | `settings.go:21` | ✅ |
| 53 | `POST` | `/api/settings/test/email` | `settings.go:18` | ✅ |
| 54 | `POST` | `/api/settings/test/s3` | `settings.go:17` | ✅ |
| 55 | `POST` | `/api/sql` | `sql.go:24` | ✅ |
| 56 | `GET` | `/extensions.js` | `extensions.go:55` | ❌ not implemented |
| 57 | `GET` | `/extensions/` | `extensions.go:49` | ❌ not implemented |
| 58 | `GET` | `/files/{path...}` | `base.go:109` | ❌ not implemented |
