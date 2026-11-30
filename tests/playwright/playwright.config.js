// Playwright config for the optional Ferrobase admin-UI smoke test.
//
// The test expects an already-running Ferrobase (or PocketBase) server:
//
//   FERROBASE_URL=http://127.0.0.1:8091 npx playwright test
//
// No webServer block on purpose: this harness must not build or start servers,
// and the Rust server currently only exposes /api/health (M0).
const { defineConfig, devices } = require('@playwright/test');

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
      use: { ...devices['Desktop Chrome'] },
    },
  ],
});