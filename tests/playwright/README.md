# Playwright admin-UI regression tests (optional)

End-to-end coverage for the embedded, Ferrobase-branded PocketBase v0.42.3
dashboard served at `/_/`. The suite logs in through the real UI as a superuser
and exercises the core pages and write flows against a live Rust server. It is
**not** wired into `tools/compat/oracle.mjs` and does not install browsers
automatically.

The tests only talk to the local Ferrobase instance; they do not depend on any
external network service.

## Quick run with a throwaway server (recommended)

After a one-time `npm install`, `run-local.mjs` builds Ferrobase, picks a free
loopback port, creates a unique temp data directory, creates the
superuser, runs the suite, then removes the data directory and stops the
server:

```bash
cd tests/playwright
npm install                 # one-time
node run-local.mjs              # all tests
node run-local.mjs admin-records.spec.js
KEEP=1 node run-local.mjs       # keep the temp dir/server log for debugging
```

The script never runs `npm install` itself and never downloads a browser. On
macOS it reuses a cached Playwright Chromium automatically; set
`CHROMIUM_PATH` to override.

## Run against an already-running server

1. Build and start Ferrobase (the suite never starts a server itself):

   ```bash
   cargo build -p ferrobase-cli
   ./target/debug/ferrobase serve --http 127.0.0.1:18091 --dir /tmp/fb-ui
   ```

2. Create the superuser the tests log in with:

   ```bash
   ./target/debug/ferrobase superuser --dir /tmp/fb-ui upsert \
     ui@example.com ui-pass-123
   ```

3. Run the suite:

   ```bash
   cd tests/playwright
   FERROBASE_URL=http://127.0.0.1:18091 \
   CHROMIUM_PATH="/path/to/Google Chrome for Testing" \
   npx playwright test
   ```

Show the browser while running:

```bash
FERROBASE_URL=http://127.0.0.1:18091 CHROMIUM_PATH="..." npx playwright test --headed
```

If a browser revision is already cached, `CHROMIUM_PATH` launches that binary
through `launchOptions.executablePath` even when it differs from the revision
the installed `@playwright/test` would download.

Environment:

| Variable | Default | Meaning |
|---|---|---|
| `FERROBASE_URL` | `http://127.0.0.1:8090` | Server base URL. |
| `FERROBASE_UI_PATH` | `/_/` | Admin UI path; useful for PocketBase versions/paths. |
| `CHROMIUM_PATH` | unset | Existing Chrome/Chrome-for-Testing binary to launch (bypasses Playwright's pinned revision). |
| `FERROBASE_SUPERUSER_EMAIL` | `ui@example.com` | Login identity. |
| `FERROBASE_SUPERUSER_PASSWORD` | `ui-pass-123` | Login password. |
| `CI` | unset | Enables the GitHub reporter and `forbidOnly`. |
| `PW_WORKERS` | `1` | Playwright worker count. Keep `1` for a shared server; higher values can race collection cleanup against sidebar refreshes. |

## What the tests check

`tests/admin-ui.spec.js` (existing smoke suite):

1. `dashboard loads at /_/ with a title and no console errors`
   - `GET /_/` → `200`, the SPA mounts, the login/dashboard shell has a
     non-empty title; then logs in and asserts the authenticated shell.
2. `superuser can log in and lands on the collections dashboard`
   - fills `#login_identity` / `#login_pass`, submits the real form;
   - `POST /api/collections/_superusers/auth-with-password` → `200` with a
     token and a `_superusers` record.
3. `collections page lists the system collections`
   - sidebar lists `users`; the collapsed `System` group shows `_superusers`
     and `_authOrigins`.
4. `creates a base collection through the UI and opens its records page`
   - **New collection** + **Create** → `POST /api/collections` `200`; the
     collection appears in the sidebar and its records page opens.
5. `settings page loads without console errors`
   - `#/settings` renders the Application settings page.
6. `logs page shows request logs after a health request`
   - an anonymous `GET /api/health` is persisted by the request logger and
     rendered on `#/logs`.
7. API bootstrap check: `GET /api/health` returns
   `{code: 200, message: "API is healthy."}`.

`tests/admin-settings-backups.spec.js`:

8. `edits, saves and persists the application name`
   - changes **Application name**, saves (`PATCH /api/settings` `200`), sees the
     success toast, reloads the page and confirms the input and
     `GET /api/settings` still return the new name;
   - restores the original name afterwards.
9. `lists backups and creates one through the UI`
   - `#/settings/backups` lists backups (or the empty state);
   - **Initialize new backup** → **Start backup** → `POST /api/backups` `200`;
   - the new `.zip` appears in the list (and after a reload), then is deleted
     through the API.

`tests/admin-records.spec.js`:

10. `creates a collection and a record through the UI`
    - creates a base collection with a `title` text field through the modal;
    - opens **New record**, fills `title`, clicks **Create**;
    - asserts `POST /api/collections/{c}/records` `200` (currently **fails**,
      see gap 1 below).
11. `edits and deletes a record through the UI`
    - seeds one record through the superuser API (setup only), opens it in the
      dashboard, edits the title (`PATCH` `200`), verifies the table;
    - selects the row, uses the bulk bar **Delete** + **Yes** and asserts
      `DELETE` `204` and the empty table.
12. `uploads a file through the record form and downloads it`
    - creates a collection with text + file fields, seeds a record, edits it in
      the UI and attaches `payload.txt` (`PATCH` `200`);
    - verifies the table link name and downloads the bytes from
      `GET /api/files/{collectionId}/{recordId}/{filename}`.
13. `tests/admin-logs.spec.js`: `filters request logs by message through the UI`
    - writes a unique 404 request, waits for it to be logged, enters
      `message~"<marker>"` in the logs search bar, asserts the API returns one
      matching row and the table renders only it (currently **fails**, see gap
      2 below).
14. `tests/admin-auth.spec.js`: `logs in as a users-collection user and reads
    the own record`
    - creates a user through the superuser API, logs in with
      `POST /api/collections/users/auth-with-password`, and uses the returned
      user token to read that user's own record.
15. `tests/admin-auth.spec.js`: `renders the auth collection API preview and
    realtime docs`
    - opens the `users` collection's **API preview**, checks the auth endpoints
      and switches to the **Realtime** tab ("Realtime (users)", SSE docs) with
      no console errors.

Every new flow also asserts that no `pageerror`/`console.error` was emitted
while the page was used.

## Known Ferrobase gaps exposed by this suite

These are asserted as intended behaviour; the tests are **not** weakened to
page-load smoke checks. They are expected to fail until the backend is fixed.

### 1. Admin-UI record creation submits `"id": ""` and gets a 400

The dashboard always includes an empty `id` in the record payload:

```json
{"id":"","title":"...","attachment":[]}
```

`crates/ferrobase-api/src/records.rs` (`create`) only autogenerates an id when
the key is **absent**:

```rust
if !data.contains_key("id") {
    data.insert("id".to_owned(), json!(generate_id(&collection)));
}
```

so the request is rejected with:

```http
400 {"data":{"id":{"code":"validation_required","message":"Cannot be blank."}}}
```

The same empty id also breaks multipart uploads on create: `apply_uploads` is
called with `record_id == ""`, and `Storage::save` fails with `invalid file
name or path: empty path component` (`500`-class path surfaced as
`400 Failed to upload file.`). PocketBase treats an empty record id as “generate
one”, so this is a compatibility gap. The suite covers the workaround-free
flows (edit/delete and upload-on-edit) separately.

### 2. `/api/logs` ignores the dashboard's parenthesized filter

The dashboard sends each filter clause wrapped in parentheses, e.g.:

```text
filter=(data.auth!='_superusers')&&(message~"pw2_log_probe_...")&&(created <= "...")
```

`crates/ferrobase-api/src/logs_api.rs` (`apply_filter`) splits on `&&` and then
matches prefixes like `message~` / `level>=` / `data.auth!=` without stripping
the surrounding `( ... )`. As a result every clause falls through and the
endpoint returns all logs (the same applies to `/api/logs/stats` and to the
“Include requests by superusers” toggle). A bare `filter=message~"..."` works,
which is why the API-level progress notes passed while the admin UI filter does
not.

## Notes

- Tests run serially by default (`workers: 1`) because they share one server
  and mutate global admin state (collections/settings). Each test still gets a
  fresh browser context and performs its own UI login. Set `PW_WORKERS` to
  experiment with parallel runs on a throwaway server.
- Created collections/users/backups use unique names and are cleaned up
  best-effort in `finally`; cleanup never masks an assertion failure.
- The settings test mutates the global application name but restores it in
  `finally`.
- The suite intentionally does not use Playwright's `webServer` option: the
  Rust server lifecycle belongs to the caller (`run-local.mjs`, CI, or a local
  shell), and CI should be able to point this suite at any already-running
  server.