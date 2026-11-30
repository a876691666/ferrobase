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
  fullyParallel: true,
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
