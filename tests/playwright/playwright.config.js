// Playwright config for the optional Ferrobase admin-UI smoke suite.
//
// The suite expects an already-running Ferrobase (or PocketBase) server with
// the admin UI mounted:
//
//   cd tests/playwright
//   FERROBASE_URL=http://127.0.0.1:8091 \
//   CHROMIUM_PATH="/path/to/Google Chrome for Testing" \
//   npx playwright test
//
// No webServer block on purpose: the Rust server lifecycle belongs to the
// caller (scripts/compat/oracle.sh, CI, or a local shell), and CI should be able
// to point this suite at any already-running server.
const { defineConfig, devices } = require('@playwright/test');

// Playwright and the cached Chromium build do not have to come from the same
// release. Setting CHROMIUM_PATH makes the suite launch an existing Chrome for
// Testing binary via `executablePath` instead of downloading the exact browser
// revision that the installed @playwright/test expects.
const chromiumExecutablePath = process.env.CHROMIUM_PATH || undefined;

module.exports = defineConfig({
  testDir: './tests',
  // A CRUD test creates a collection through the modal, seeds a record through
  // the API, uploads a file and downloads it. Under a fully parallel run on a
  // shared laptop/server that can take longer than Playwright's 30s default.
  timeout: 60_000,
  fullyParallel: true,
  // Every test drives the same dashboard/server state: collections are created
  // and deleted, settings are changed, and the collections sidebar refreshes
  // globally. With multiple workers another test's cleanup can delete the
  // collection the sidebar is fetching, producing a transient 404
  // `console.error` in an unrelated test. One worker keeps the suite
  // deterministic; override with PW_WORKERS on a throwaway server if desired.
  workers: process.env.PW_WORKERS ? Number(process.env.PW_WORKERS) : 1,
  forbidOnly: !!process.env.CI,
  retries: 0,
  reporter: process.env.CI ? [['list'], ['github']] : [['list']],
  use: {
    baseURL: process.env.FERROBASE_URL || 'http://127.0.0.1:8090',
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: chromiumExecutablePath
          ? { executablePath: chromiumExecutablePath }
          : {},
      },
    },
  ],
});
