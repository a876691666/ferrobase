# Playwright admin-UI smoke tests (optional)

End-to-end smoke coverage for the reused PocketBase v0.42.3 dashboard served by
Ferrobase at `/_/`. The suite logs in through the real UI as a superuser and
exercises the core pages against a live Rust server. It is **not** wired into
`scripts/compat/oracle.sh` and does not install browsers automatically.

## Prerequisites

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

3. Install Playwright (one-time):

   ```bash
   cd tests/playwright
   npm install
   ```

   `npm run install:browsers` downloads the exact Chromium revision the
   installed `@playwright/test` expects. If a browser is already cached, point
   the suite at its Chrome for Testing binary instead — Playwright then launches
   that binary through `launchOptions.executablePath` even when the revision
   differs from the one it would download:

   ```bash
   CHROMIUM_PATH="/Users/you/Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
   ```

## Run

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

Environment:

| Variable | Default | Meaning |
|---|---|---|
| `FERROBASE_URL` | `http://127.0.0.1:8090` | Server base URL. |
| `FERROBASE_UI_PATH` | `/_/` | Admin UI path; useful for PocketBase versions/paths. |
| `CHROMIUM_PATH` | unset | Existing Chrome/Chrome-for-Testing binary to launch (bypasses Playwright's pinned revision). |
| `FERROBASE_SUPERUSER_EMAIL` | `ui@example.com` | Login identity. |
| `FERROBASE_SUPERUSER_PASSWORD` | `ui-pass-123` | Login password. |
| `CI` | unset | Enables the GitHub reporter and `forbidOnly`. |

If `npm install` is unavailable or browsers cannot be installed, skip this
suite; the Python differential harness covers the API contract without a
browser.

## What the tests check

1. `dashboard loads at /_/ with a title and no console errors`
   - `GET /_/` → `200`, the SPA mounts, and the login/dashboard shell has a
     non-empty title;
   - then logs in and asserts the authenticated shell also has a title;
   - fails on any `pageerror` or `console.error` (the message includes the
     failing URL/asset when it comes from a network error).
2. `superuser can log in and lands on the collections dashboard`
   - fills `#login_identity` / `#login_pass`, submits the real form;
   - `POST /api/collections/_superusers/auth-with-password` → `200` with a token
     and a `_superusers` record;
   - lands on the collections view (not `#/login`).
3. `collections page lists the system collections`
   - the sidebar lists `users`;
   - expanding the collapsed `System` group shows `_superusers` (and other
     system collections loaded from `/api/collections`).
4. `creates a base collection through the UI and opens its records page`
   - opens **New collection**, names it uniquely, submits **Create**;
   - `POST /api/collections` → `200`;
   - the collection appears in the sidebar and the dashboard navigates to its
     records page with a records table;
   - best-effort `DELETE /api/collections/<name>` cleanup afterwards.
5. `settings page loads without console errors`
   - `#/settings` renders the Application settings page (`/api/settings`) with
     no browser errors.
6. `logs page shows request logs after a health request`
   - makes an anonymous `GET /api/health`;
   - polls `/api/logs` until the request logger persists it;
   - `#/logs` renders the entry (`GET /api/health`, `status: 200`).

Plus the API bootstrap check: `GET /api/health` returns
`{code: 200, message: "API is healthy."}`.

## Notes

- Tests run in parallel and each one gets a fresh browser context, so every
  test performs its own UI login.
- The created collection name is unique per run (`ui_smoke_<time>_<random>`);
  cleanup is best-effort and never masks an assertion failure.
- The suite intentionally does not use Playwright's `webServer` option: the
  Rust server lifecycle belongs to the caller, and CI should be able to point
  this suite at any already-running server.
