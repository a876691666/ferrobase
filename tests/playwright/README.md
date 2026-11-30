# Playwright admin-UI smoke tests (optional)

A deliberately small skeleton for the Ferrobase admin UI. It is **not** wired
into `scripts/compat/oracle.sh` and does not install browsers automatically.

## Status at M0

Ferrobase only mounts `/api/health`; `/_/` returns the 404 envelope. The
dashboard test therefore probes the route first and **skips itself** when it
sees a 404. The API health test runs today.

## Run

```bash
cd tests/playwright

# one-time, if Playwright and Chromium are available/allowed
npm install
npm run install:browsers        # downloads Chromium (~150 MB, optional)

# point at a running server (default: http://127.0.0.1:8090)
FERROBASE_URL=http://127.0.0.1:18091 npm test

# show the browser
FERROBASE_URL=http://127.0.0.1:8090 npm run test:headed
```

Environment:

| Variable | Default | Meaning |
|---|---|---|
| `FERROBASE_URL` | `http://127.0.0.1:8090` | Server base URL. |
| `FERROBASE_UI_PATH` | `/_/` | Admin UI path; useful for PocketBase versions/paths. |
| `CI` | unset | Enables the GitHub reporter and `forbidOnly`. |

If `npm install` is unavailable or browsers cannot be downloaded, skip this
suite; the Python differential harness covers the API contract without it.

## What the tests check

1. `serves the PocketBase dashboard`
   - skips when `GET /_/` is 404 (M0);
   - otherwise expects `200`, `text/html`, a visible page and a non-empty title.
2. `serves the health endpoint used by the UI bootstrap`
   - `GET /api/health` → `200` and the `{code: 200, message: "API is healthy."}`
     envelope (runs at M0).

## M1 enablement

When `ferrobase-ui` serves the reused `ui/dist` at `/_/`:

1. Start Ferrobase (e.g. `target/debug/ferrobase serve --http 127.0.0.1:8091 --dir /tmp/fb-ui`).
2. Run `FERROBASE_URL=http://127.0.0.1:8091 npm test`.
3. The first test stops skipping and asserts the dashboard; the skip message
   in `tests/admin-ui.spec.js` can then be removed.
4. Extend coverage (login page, install screen, collections list) once the
   corresponding M1/M3 routes land. Keep browser tests optional so the main
   `cargo test` / oracle workflow needs no browser download.

The suite intentionally does not use Playwright's `webServer` option: the Rust
server lifecycle belongs to `scripts/compat/oracle.sh`, and CI should be able
to point this suite at an already-running server.