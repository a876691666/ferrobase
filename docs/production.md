# Production notes

Ferrobase is a single binary with a single data directory. This page covers the
operational details that are not obvious from the CLI: what is on disk, how to
back it up, how to run it behind a reverse proxy, under systemd or in Docker,
and the two settings that can lock you out (`--encryptionEnv` and
`superuserIPs`).

## 1. Deployment model

- **One process per data directory.** SQLite runs in WAL mode; a second
  Ferrobase process on the same directory is not supported. Scale vertically,
  not by running replicas over the same files.
- **The binary is the server.** There is no JS runtime, no `pb_hooks/`, and no
  external service to install. `ferrobase serve` opens the data directory,
  bootstraps the schema (idempotent `CREATE TABLE IF NOT EXISTS`) and listens on
  the address given by `--http`.
- **User migrations are explicit.** Migrations compiled into the binary are
  applied by `ferrobase migrate up --dir <dir>` — run that as a release step
  before starting the new binary, or rely on the idempotent bootstrap for schema
  that did not change.
- **Health check:** `GET /api/health` returns
  `{"message":"API is healthy.","code":200,"data":{}}` with HTTP 200.
- **Admin UI:** `/_/` serves the Ferrobase-branded dashboard. It keeps
  PocketBase v0.42.3's routes, login flow, collections/records/settings/logs/
  backups screens and API calls; only the branding (title, logo, favicons and
  the indigo/cream theme) differs. See [branding.md](branding.md).
- **Dashboard sessions:** the dashboard superuser store stays keyed
  `__pb_superusers__/<mount>`; the bundled SDK default is `ferrobase_auth`.
  Existing PocketBase dashboard sessions therefore keep working. API tokens and
  record/superuser data are unaffected.
- **Logs:** structured `tracing` output on stdout/stderr and request rows in the
  logs database (`/api/logs`). Run under systemd/Docker and ship stdout, or
  scrape `/api/logs` as a superuser.

## 2. Data directory

`--dir` defaults to `pb_data` **next to the executable** (`argv[0]`'s
directory), exactly like PocketBase's `DefaultDataDir`. It does not follow the
process working directory. Invoking through `$PATH` (bare binary name) falls
back to the working directory and a symlink uses the symlink's directory, like
Go. Use an explicit absolute `--dir` in production. Layout:

| Path | Contents |
|---|---|
| `data.db` | Main SQLite database (`_params`, `_collections`, `_migrations`, records). WAL mode adds `data.db-wal` / `data.db-shm`. |
| `auxiliary.db` | Logs database (`_logs` rows, request log retention). Created on first use. |
| `storage/<collectionId>/<recordId>/<filename>` | Record files and OAuth avatars, PocketBase-compatible naming. Thumbnails live next to the original under `thumbs_<filename>/<size>_<filename>`. When S3 is enabled this tree is not used for record files. |
| `backups/*.zip` | Backup archives (`pb_backup_*.zip` manual, `@auto_pb_backup_*.zip` automatic). |
| `.pb_temp_to_delete/` | Scratch space for archive creation/restore. Safe to remove while the server is stopped. |
| `.autocert_cache/` | TLS state only when `serve` runs HTTPS with a DNS domain: ACME account key and issued certificate, plus a Go `autocert.DirCache`-compatible mirror. Mode `0700`/`0600`; safe to delete to force re-issuance. See [tls.md](tls.md#certificate-cache) for the format and the PocketBase migration rules. |
| `<dataDir>/../pb_migrations/` | Only Rust stubs written by `ferrobase migrate create`. PocketBase JS/TS migrations in this directory are detected and rejected (see below). |

Operational rules:

- Own the directory by the service user, mode `0700` for the directory and
  `0600` for the database files (`UMask=0077` in the systemd unit below). The
  directory contains password hashes, tokens' signing material and record data —
  never serve it from a web server.
- One filesystem with enough space for `data.db` + `storage/` + `backups/`.
  Backups are full copies; size the volume for at least the retention window.
- Do not copy `data.db` with `cp` while the server is running: WAL contents may
  live in `data.db-wal`. Use the backup API (below), `sqlite3 data.db ".backup
  copy.db"`, or stop the server first.
- **JavaScript migrations are not supported.** Ferrobase has no JS runtime, so
  `serve`, every `superuser` command and `migrate up|down|history` fail with exit
  code 1 when the selected migrations directory contains `.js`/`.ts` files. The
  selected directory is `--migrationsDir` when given, otherwise the default
  `<dataDir>/../pb_migrations`; an empty/missing directory or one with only
  non-JavaScript files (such as Rust stubs) is accepted, matching PocketBase,
  which ignores everything except `.js`/`.ts`. This is intentional: booting
  without the JS migrations would silently serve a schema that was never
  applied. Port the migrations to compiled Rust (`ferrobase migrate create`) or
  run PocketBase for that step before switching binaries. There is no
  JS→Rust migration runner and none is planned
  ([ADR 0005](adr/0005-no-js-migrations.md)): JS-migration projects are not
  adopted as-is.

## 3. First run and superusers

```bash
install -d -m 0700 -o ferrobase -g ferrobase /var/lib/ferrobase/pb_data
ferrobase superuser --dir /var/lib/ferrobase/pb_data upsert admin@example.com
# prompts are not supported; pass the password as the last argument, or use a
# secret manager to build the command, e.g.:
#   ferrobase superuser --dir ... upsert admin@example.com "$(cat /run/secrets/pb_admin)"
ferrobase serve --http 127.0.0.1:8090 --dir /var/lib/ferrobase/pb_data
```

`superuser create` fails if the email exists, `upsert` creates or resets the
password. Emails are validated with PocketBase's `is.EmailFormat` rule and
passwords must contain 8–71 Unicode characters; `delete` refuses to remove the
last superuser. Messages and exit codes match the Go CLI (for example
`failed to delete superuser "admin@example.com": You can't delete the only existing superuser.`),
and `superuser ips` rejects invalid IP/CIDR entries before saving. The superuser
CLI opens the same SQLite database; it is safest to run it before starting (or
after stopping) the server. The admin UI login is at `/_/`.

## 4. Backups

Ferrobase produces PocketBase-style zip archives through `BackupManager` (a
`VACUUM INTO` snapshot of `data.db`, plus the `storage/` tree; automatic backups
also snapshot `auxiliary.db`).

**Manual backup over HTTP** (superuser token in `Authorization`, no `Bearer`
prefix; an optional `{"name":"..."}` body must be a lowercase `.zip` key):

```bash
curl -s -X POST http://127.0.0.1:8090/api/backups \
  -H "Authorization: $SUPERUSER_TOKEN"
curl -s http://127.0.0.1:8090/api/backups -H "Authorization: $SUPERUSER_TOKEN"

# Downloads need a short-lived file token, not the Authorization header:
FILE_TOKEN=$(curl -s -X POST http://127.0.0.1:8090/api/files/token \
  -H "Authorization: $SUPERUSER_TOKEN" \
  | node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).token)')
curl -s -o pb_backup_acme_20260101000000.zip \
  "http://127.0.0.1:8090/api/backups/pb_backup_acme_20260101000000.zip?token=$FILE_TOKEN"
```

`GET /api/backups` lists `{key, modified, size}`; `DELETE /api/backups/{key}`
removes one; `POST /api/backups/upload` stores a zip uploaded as multipart
(`backup` field; the upload file name becomes the key). The HTTP handler builds
the whole archive before responding, so very large data directories should use
the scheduled path below.

**Scheduled backups.** Set `backups.cron` (5-field cron, empty = disabled) and
`backups.cronMaxKeep` in the settings — Admin UI → Settings → Backups, or
`PATCH /api/settings`. The job re-registers on every settings save, so no
restart is needed. Automatic archives are pruned to `cronMaxKeep` (0 = keep
all).

```json
{"backups": {"cron": "0 3 * * *", "cronMaxKeep": 7}}
```

**Off-host copies.** Set `backups.s3.enabled` (plus bucket/region/endpoint and
credentials) and the backup runner uploads every archive — manual, uploaded and
`__pbAutoBackup__` — to the bucket root, keeping `cronMaxKeep` retention over
the objects' `LastModified`. Without S3, download archives
(`GET /api/backups/{key}?token=$FILE_TOKEN`) or sync the `backups/` directory
with restic/rclone/rsync. Include the data directory in host-level snapshots
only if they are crash-consistent; the zip path is the supported one.

**S3 restore download cap.** A live restore downloads the S3 archive into
`pb_data/.pb_temp_to_delete` before extracting it. Ferrobase bounds that
download at **20 GiB** by default (the same allowance as uploaded backup
archives), checks the `HEAD Object` size first and enforces the same budget
while streaming a `GET` that lies about or omits `Content-Length`. Raise it for
larger `pb_data` volumes, or set `0` to disable the cap:

```bash
FERROBASE_BACKUP_MAX_DOWNLOAD_BYTES=53687091200 ferrobase serve --http=127.0.0.1:8090
```

The value is read at startup (restart after changing it). It is deliberately an
environment/`Config` knob rather than a `settings.backups` field so the stored
settings JSON stays byte-compatible with PocketBase; Go's own
`core/backup_restore.go` uses an unbounded `io.Copy`. Local backups are restored
in place and ignore this cap.

**Restore over the API (live).** Upload then restore; both need a superuser
token. The upload field is `backup`:

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  http://127.0.0.1:8090/api/backups/upload \
  -H "Authorization: $SUPERUSER_TOKEN" \
  -F "backup=@pb_backup_acme_20260101000000.zip;filename=drill_api_restore.zip"
curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  http://127.0.0.1:8090/api/backups/drill_api_restore.zip/restore \
  -H "Authorization: $SUPERUSER_TOKEN"
```

`restore` answers `204` first, then stages the archive (download, extract,
validate `data.db`) while the server keeps serving, quiesces the database pools,
swaps `pb_data` and re-execs with the same arguments. A download or extraction
failure is logged with Go's `[key: …]` prefix and the **process keeps running**
with the previous data. Once the swap has started, the previous data directory
is kept and the process restarts with it on failure. After the `204`, poll an
authenticated data endpoint (login + expected collection/record count) until
the restored data is visible — `/api/health` alone is also answered by the old
process. Keep a second copy of the archive anyway.

**Restore offline into a clean directory (verified).**

```bash
systemctl stop ferrobase
cd /var/lib/ferrobase
mv pb_data pb_data.before-restore
mkdir -m 0700 pb_data
unzip -t /path/to/pb_backup_acme_....zip          # verify before extracting
unzip -q /path/to/pb_backup_acme_....zip -d pb_data
chown -R ferrobase:ferrobase pb_data
systemctl start ferrobase
curl -fsS http://127.0.0.1:8090/api/health
# log in with a superuser and check the collection schema, record count,
# one file sha256 and the settings before removing pb_data.before-restore
```

The archive's top level is the contents of `pb_data` (`data.db`,
`auxiliary.db`, `storage/`, `types.d.ts`) — do not extract into a nested
`pb_data/pb_data`. Keep the previous directory until the restored instance
passes the checks.

**RPO / RTO.** RPO is the `backups.cron` interval plus the time for the archive
to reach its off-host copy (S3 upload or download). A one-minute cron produced a
valid archive on the next minute (RPO ≤ 60 s); `0 3 * * *` gives RPO ≤ 24 h, and
a 15-minute cron RPO ≤ 15 min. With `backups.s3.enabled`, a failed upload fails
the backup, so an unavailable bucket directly extends RPO. Measured on
2026-12-01 (232 KB archive, 25 records, 2 files): backup 0.015 s, download
0.002 s, clean-directory restore **0.50 s** end to end, live API restore
**1.32 s** after the restore call. RTO scales with archive size (extract +
SQLite open) and must also budget host provisioning and archive transfer;
rehearse against production-sized data. Full drill record:
[audit/backup-restore.md](audit/backup-restore.md).

## 5. Settings encryption (`--encryptionEnv`)

`--encryptionEnv NAME` is a **global** flag (`ferrobase --encryptionEnv NAME
serve ...` or `ferrobase serve ... --encryptionEnv NAME`). It names an
environment variable; when that variable holds a **16, 24 or 32 character** key
(AES-128/192/256, like Go's `aes.NewCipher`), the `_params.settings` row is
stored as a Go-compatible AES-GCM value (`base64(nonce || ciphertext || tag)`).
When the variable is unset or empty the row is plain JSON, and plain JSON is
always tried first on load, so adding the flag to an existing unencrypted data
directory keeps working. Settings written by PocketBase with any of the three
key sizes decrypt in Ferrobase, and Ferrobase-written settings decrypt in
PocketBase with the same key.

```bash
# /etc/ferrobase/env (mode 0600, owned by root)
FERROBASE_SETTINGS_KEY=0123456789abcdef0123456789abcdef
```

- The flag stores the **variable name**, not the key: never put the key in the
  unit file or image; inject it from a secret manager or an `EnvironmentFile`.
- Keep the key stable. If the row is encrypted and the variable is missing or
  wrong, `serve` fails at startup (`--encryptionEnv` value is quoted in the
  error). Restoring a backup requires the key that was active when the settings
  were saved.
- Rotation is manual: there is no dual-key mode. Stop the server, decrypt the
  `_params.settings` row with the old key and re-encrypt it with the new one
  (same AES-GCM format for the key size you choose), or start from a fresh
  `_params` row and re-apply settings. Back up `data.db` first.
- `--encryptionEnv` also applies to `superuser` and `migrate` commands.

## 6. Superuser IP allowlist (`superuserIPs`)

`settings.superuserIPs` is a list of exact IPs and/or CIDRs. Empty (default)
allows every IP. **A non-empty list is enforced for superuser requests only**;
regular record auth and public routes are unaffected.

```json
{"superuserIPs": ["203.0.113.10", "10.0.0.0/8"]}
```

Set it through the Admin UI settings page or `PATCH /api/settings` as a
superuser. Two caveats:

- Behind a reverse proxy, the peer address is the proxy. Configure
  `trustedProxy.headers` (for example `["X-Forwarded-For"]`) and
  `trustedProxy.useLeftmostIP` (`true` for the client-origin entry) so
  `superuserIPs` and rate limits see the real client IP. Only trust headers set
  by your own proxy; do not pass client-supplied `X-Forwarded-For` through.
- Misconfiguration can lock all superusers out of `/api/*` (403). Keep an
  allowlisted jump host, and use the local CLI (`ferrobase superuser ...`) for
  recovery — it bypasses HTTP entirely.

## 6b. TLS and the ACME cache

`ferrobase serve example.com` and `--https` keep TLS state in
`<dataDir>/.autocert_cache`, the same directory PocketBase uses. Ferrobase
writes the native `rustls-acme` entries and a Go `autocert.DirCache` mirror, so
PocketBase can read a Ferrobase-produced cache and switch back without
re-issuance. Ferrobase also imports a Go account key. A Go certificate is
imported when one Go file covers the whole requested host set; Go normally
stores one certificate per host (`example.com` and `www.example.com`
separately), which cannot be merged into Ferrobase's single multi-host
certificate, so the first PocketBase → Ferrobase switch logs a warning and
requests one new certificate. See
[tls.md](tls.md#certificate-cache) for the exact format and migration rules.

- Cache files are private (`0600`); the directory is `0700`.
- An incompatible existing cache is reported at startup instead of being
  silently ignored.
- IP addresses and local names use a cached self-signed certificate
  (`<dataDir>/.autocert_cache/ferrobase-local-*`), because public ACME cannot
  issue for them. This is the documented local-TLS improvement over
  PocketBase v0.42.3.
- Set `FERROBASE_ACME_DIRECTORY` to point at a private ACME directory; it
  defaults to Let's Encrypt production.

## 7. Reverse proxy (nginx / Caddy)

Terminate TLS at the proxy and forward to Ferrobase on loopback. Requirements:

- forward `Host` and `X-Forwarded-For` / `X-Forwarded-Proto`;
- disable response buffering and raise read timeouts for the realtime SSE
  endpoint `/api/realtime`;
- allow request bodies up to Ferrobase's 32 MiB router limit (batch/records);
- do not cache `/_/` or `/api/` responses.

nginx:

```nginx
server {
    listen 443 ssl http2;
    server_name pb.example.com;

    ssl_certificate     /etc/letsencrypt/live/pb.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/pb.example.com/privkey.pem;

    client_max_body_size 32m;

    location / {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # SSE (/api/realtime) must stream, not buffer.
        proxy_buffering off;
        proxy_cache off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

Caddy:

```caddyfile
pb.example.com {
    request_body {
        max_size 32MB
    }
    reverse_proxy 127.0.0.1:8090 {
        flush_interval -1
    }
}
```

With either proxy, add `X-Forwarded-For` to `trustedProxy.headers` (and choose
the left/rightmost IP) if you use `superuserIPs` or per-IP rate limits.

## 8. systemd

```ini
# /etc/systemd/system/ferrobase.service
[Unit]
Description=Ferrobase (PocketBase-compatible BaaS)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ferrobase
Group=ferrobase
WorkingDirectory=/var/lib/ferrobase
EnvironmentFile=-/etc/ferrobase/env
ExecStart=/usr/local/bin/ferrobase serve \
    --http 127.0.0.1:8090 \
    --dir /var/lib/ferrobase/pb_data
# Add --encryptionEnv FERROBASE_SETTINGS_KEY when settings encryption is used.
Restart=on-failure
RestartSec=2
TimeoutStopSec=30

# Hardening: only the data directory is writable.
UMask=0077
LimitNOFILE=65536
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/ferrobase

[Install]
WantedBy=multi-user.target
```

`systemctl stop` sends SIGTERM; Ferrobase handles it like Ctrl+C, stops the cron
ticker, fires the terminate hook and releases SQLite before exiting (the same
applies to `docker stop`, with `TimeoutStopSec` / Docker's 10s default).

Upgrade: apply migrations, swap the binary, restart, then check
`/api/health`:

```bash
systemctl stop ferrobase
install -m 0755 ferrobase-new /usr/local/bin/ferrobase
sudo -u ferrobase /usr/local/bin/ferrobase migrate up --dir /var/lib/ferrobase/pb_data
systemctl start ferrobase
curl -fsS http://127.0.0.1:8090/api/health
```

Take a backup (or a filesystem snapshot) before upgrading, and keep the previous
binary so a rollback is `install` + restart.

## 9. Docker

The repository `Dockerfile` builds a slim image that runs as uid/gid 1000 with
`/pb_data` as the only writable path:

```bash
docker build -t ferrobase:local .
docker run -d --name ferrobase \
  -p 127.0.0.1:8090:8090 \
  -v ferrobase_data:/pb_data \
  --restart unless-stopped \
  ferrobase:local
```

- The default command is `serve --http 0.0.0.0:8090 --dir /pb_data`; override
  the arguments to add flags (for example `--encryptionEnv`).
- Named volumes inherit the image's `/pb_data` ownership (uid 1000). Bind mounts
  must be `chown 1000:1000` and mode `0700`.
- Set `FERROBASE_SETTINGS_KEY` with `-e`/`--env-file` and append
  `--encryptionEnv FERROBASE_SETTINGS_KEY`; never bake the key into the image.
- Back up with the HTTP API (`POST /api/backups`, then download the archive),
  or stop the container and archive the volume's `pb_data` directory. Copy
  archives off the host; a volume snapshot alone does not protect against host
  loss.
- Put the container behind the same reverse proxy (bind the published port to
  `127.0.0.1`), and keep the data volume on the host for easy restore.
- One container per data volume; no shared-volume replicas.

## 10. Quick production checklist

- [ ] Binary deployed with a pinned version; `ferrobase --version` recorded.
- [ ] `--dir` on a persistent volume owned by the service user, `0700`.
- [ ] Superuser created out-of-band; password from a secret manager.
- [ ] `backups.cron` + `cronMaxKeep` set; an off-host copy job exists.
- [ ] Restore procedure rehearsed once.
- [ ] TLS + reverse proxy; realtime SSE not buffered.
- [ ] `trustedProxy` configured if `superuserIPs`/rate limits are used.
- [ ] `--encryptionEnv` key stored in a secret manager and backed up separately.
- [ ] `/api/health` monitored, stdout logs shipped, disk space alerted.