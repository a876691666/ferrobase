// Admin UI smoke test.
//
// M0 does not mount /_/ yet, so the test probes the route first and skips
// itself (rather than failing) while Ferrobase returns 404. Once ferrobase-ui
// serves ui/dist in M1 the same test starts asserting the page for real.
//
// Requirement for a real run: a server with the admin UI mounted, e.g. the Go
// oracle (`pb-oracle serve --http=127.0.0.1:8090 --dir=/tmp/pb-ui`) or the Rust
// server after M1.
const { test, expect } = require('@playwright/test');

const UI_PATH = process.env.FERROBASE_UI_PATH || '/_/';

test.describe('Ferrobase admin UI', () => {
  test('serves the PocketBase dashboard', async ({ page, request }) => {
    const probe = await request.get(UI_PATH, { failOnStatusCode: false });

    test.skip(
      probe.status() === 404,
      `Ferrobase returned 404 for ${UI_PATH}: the admin UI is mounted in M1 ` +
        '(ferrobase-ui serves the reused ui/dist assets).'
    );

    expect(probe.status()).toBe(200);
    expect(probe.headers()['content-type'] || '').toContain('text/html');

    const response = await page.goto(UI_PATH);
    expect(response?.status()).toBe(200);

    // The dashboard renders an app root; do not depend on PocketBase-specific
    // markup beyond "the page is visible and has a title".
    await expect(page.locator('#app, body')).toBeVisible();
    const title = (await page.title()).trim();
    expect(title.length).toBeGreaterThan(0);
  });

  test('serves the health endpoint used by the UI bootstrap', async ({ request }) => {
    const response = await request.get('/api/health', { failOnStatusCode: false });
    expect(response.status()).toBe(200);
    const body = await response.json();
    expect(body.code).toBe(200);
    expect(body.message).toBe('API is healthy.');
  });
});