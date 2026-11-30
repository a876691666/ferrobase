// Admin UI smoke tests for the reused PocketBase dashboard.
//
// The suite drives the real v0.42.3 dashboard served by Ferrobase at `/_/`:
// it logs in as a superuser through the UI and exercises the core pages
// (dashboard, collections, records, settings and logs). It expects an
// already-running Ferrobase server and a superuser created with:
//
//   ferrobase superuser --dir /tmp/fb-ui upsert ui@example.com ui-pass-123
//
// Run with:
//
//   FERROBASE_URL=http://127.0.0.1:18091 \
//   CHROMIUM_PATH="/path/to/Google Chrome for Testing" \
//   npx playwright test
const { test, expect } = require('@playwright/test');

const UI_PATH = process.env.FERROBASE_UI_PATH || '/_/';
const SUPERUSER_EMAIL = process.env.FERROBASE_SUPERUSER_EMAIL || 'ui@example.com';
const SUPERUSER_PASSWORD = process.env.FERROBASE_SUPERUSER_PASSWORD || 'ui-pass-123';

/**
 * Records `pageerror` and `console.error` events for the lifetime of a page.
 *
 * The dashboard is a browser app: a missing API route or a broken asset shows
 * up here long before a locator assertion fails, and the message includes the
 * failing URL so a Ferrobase gap can be reported with evidence.
 */
function watchBrowserErrors(page) {
  const errors = [];

  page.on('pageerror', (error) => {
    errors.push(`pageerror: ${error.message}`);
  });

  page.on('console', (message) => {
    if (message.type() !== 'error') {
      return;
    }
    errors.push(`console.error: ${message.text()}`);
  });

  return {
    errors,
    async expectClean(label) {
      expect(
        errors,
        `${label}: unexpected browser errors:\n${errors.join('\n')}`
      ).toEqual([]);
    },
  };
}

/** Logs in through the real dashboard login form and waits for the app shell. */
async function login(page) {
  await page.goto(UI_PATH);

  const identity = page.locator('#login_identity');
  await expect(identity).toBeVisible({ timeout: 15_000 });
  await identity.fill(SUPERUSER_EMAIL);
  await page.locator('#login_pass').fill(SUPERUSER_PASSWORD);

  const authResponsePromise = page.waitForResponse(
    (response) =>
      response.url().includes('/auth-with-password') &&
      response.request().method() === 'POST'
  );
  await page.getByRole('button', { name: 'Login', exact: true }).click();
  const authResponse = await authResponsePromise;
  expect(
    authResponse.status(),
    `POST ${authResponse.url()} should authenticate the superuser`
  ).toBe(200);

  await expect(page.locator('.app-main-nav')).toBeVisible({ timeout: 15_000 });
  await page.waitForFunction(() => {
    const { hash } = window.location;
    return hash !== '' && hash !== '#/login' && !!document.querySelector('.app-main-nav');
  });
}

/** Reads the superuser auth token the dashboard persisted in localStorage. */
async function superuserToken(page) {
  return page.evaluate(() => {
    for (let index = 0; index < window.localStorage.length; index += 1) {
      const key = window.localStorage.key(index);
      if (!key || !key.startsWith('__pb_superusers__')) {
        continue;
      }
      try {
        const value = JSON.parse(window.localStorage.getItem(key));
        if (value && typeof value.token === 'string' && value.token.length > 0) {
          return value.token;
        }
      } catch {
        // Ignore malformed storage entries and keep looking.
      }
    }
    return null;
  });
}

/** Expands the collapsed "System" group in the collections sidebar. */
async function openSystemCollections(page) {
  const group = page.locator('.collections-list details.nav-group-system-collections');
  await expect(group).toHaveCount(1);
  if (!(await group.evaluate((element) => element.open))) {
    await group.locator('summary').click();
  }
  await expect(group.locator('button[title="_superusers"]')).toBeVisible();
}

test.describe('Ferrobase admin UI', () => {
  test('dashboard loads at /_/ with a title and no console errors', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    const response = await page.goto(UI_PATH);
    expect(response?.status()).toBe(200);
    // Guest and authenticated dashboards both mount one of these.
    await expect(page.locator('#login_identity, .app-main-nav').first()).toBeVisible({
      timeout: 15_000,
    });

    const shellTitle = (await page.title()).trim();
    expect(shellTitle.length, 'the dashboard shell must have a non-empty title').toBeGreaterThan(0);

    // The actual dashboard is behind the superuser login; verify the
    // authenticated shell too, so this test runs with the same UI state as the
    // rest of the suite.
    await login(page);
    await expect(page.locator('.app-main-nav')).toBeVisible();
    const dashboardTitle = (await page.title()).trim();
    expect(
      dashboardTitle.length,
      'the authenticated dashboard must have a non-empty title'
    ).toBeGreaterThan(0);

    await monitor.expectClean('dashboard');
  });

  test('superuser can log in and lands on the collections dashboard', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await page.goto(UI_PATH);
    await expect(page.locator('#login_identity')).toBeVisible({ timeout: 15_000 });

    await page.locator('#login_identity').fill(SUPERUSER_EMAIL);
    await page.locator('#login_pass').fill(SUPERUSER_PASSWORD);

    const authResponsePromise = page.waitForResponse(
      (response) =>
        response.url().includes('/auth-with-password') &&
        response.request().method() === 'POST'
    );
    await page.getByRole('button', { name: 'Login', exact: true }).click();

    const authResponse = await authResponsePromise;
    expect(
      authResponse.status(),
      `POST ${authResponse.url()} should authenticate the superuser`
    ).toBe(200);
    const authBody = await authResponse.json();
    expect(authBody.token, 'login response must contain a token').toBeTruthy();
    expect(authBody.record?.collectionName).toBe('_superusers');

    await expect(page.locator('.app-main-nav')).toBeVisible({ timeout: 15_000 });
    await expect(page).not.toHaveURL(/#\/login/);
    await expect(page.locator('.app-main-nav a[href="#/collections"]')).toBeVisible();
    await expect(page.locator('.collections-list')).toBeVisible();

    await monitor.expectClean('login');
  });

  test('collections page lists the system collections', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const collectionsList = page.locator('.collections-list');
    await expect(collectionsList).toBeVisible();
    await expect(collectionsList.locator('button[title="users"]')).toBeVisible();

    await openSystemCollections(page);
    const systemGroup = collectionsList.locator(
      'details.nav-group-system-collections'
    );
    await expect(systemGroup.locator('button[title="_superusers"]')).toBeVisible();
    await expect(systemGroup.locator('button[title="_authOrigins"]')).toBeVisible();

    await monitor.expectClean('collections');
  });

  test('creates a base collection through the UI and opens its records page', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    // Unique per test run so parallel work and repeated runs cannot collide.
    const name = `ui_smoke_${Date.now().toString(36)}_${Math.random()
      .toString(36)
      .slice(2, 6)}`;
    let created = false;

    try {
      await page.getByRole('button', { name: 'New collection', exact: true }).click();

      const modal = page.locator('.modal.collection-upsert-modal');
      await expect(modal).toBeVisible();
      await modal.locator('input[name="name"]').fill(name);

      const createResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname === '/api/collections' &&
          response.request().method() === 'POST'
      );
      await modal
        .locator('.modal-footer')
        .getByRole('button', { name: 'Create', exact: true })
        .click();

      const createResponse = await createResponsePromise;
      expect(
        createResponse.status(),
        `POST ${createResponse.url()} should create the collection`
      ).toBe(200);
      const createdCollection = await createResponse.json();
      expect(createdCollection.name).toBe(name);
      created = true;

      await expect(modal).toBeHidden();
      await expect(page).toHaveURL(
        new RegExp(`#/collections\\?collection=${name}`)
      );
      await expect(page.locator(`.collections-list button[title="${name}"]`)).toBeVisible();

      // Creating a collection redirects the dashboard to its records page.
      await expect(page.locator('.page[data-pb="pageCollections"]')).toBeVisible();
      const recordsTable = page.locator('.records-table');
      await expect(recordsTable).toBeVisible();
      await expect(recordsTable).toContainText('created');
      await expect(recordsTable).toContainText('updated');

      await monitor.expectClean('create collection');
    } finally {
      // Best-effort cleanup: the suite may run against a shared/throwaway
      // server, and a failed cleanup must not mask the real assertion failure.
      if (created) {
        const token = await superuserToken(page);
        if (token) {
          const deleted = await page.request.delete(`/api/collections/${name}`, {
            headers: { Authorization: token },
          });
          if (!deleted.ok()) {
            test.info().annotations.push({
              type: 'cleanup',
              description: `Failed to delete ${name}: HTTP ${deleted.status()}`,
            });
          }
        }
      }
    }
  });

  test('settings page loads without console errors', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);
    await page.locator('.app-main-nav a[href="#/settings"]').click();
    await expect(page).toHaveURL(/#\/settings/);

    const settingsPage = page.locator('.page-application-settings');
    await expect(settingsPage).toBeVisible({ timeout: 15_000 });
    await expect(settingsPage).toContainText('Application name');
    await expect(settingsPage).toContainText('Save changes');

    await monitor.expectClean('settings');
  });

  // NOTE: this covers the page load and the request-logging pipeline. Ferrobase
  // currently ignores the `filter` query parameter on GET /api/logs and
  // GET /api/logs/stats, so the dashboard's logs search and "Include requests by
  // superusers" controls are inert (the page loads, but always shows all rows).
  // That is a Ferrobase API gap recorded in the lane report, not a UI-load
  // failure, so it does not gate this smoke suite.
  test('logs page shows request logs after a health request', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const healthResponse = await page.request.get('/api/health');
    expect(healthResponse.status(), 'GET /api/health should succeed').toBe(200);

    const token = await superuserToken(page);
    expect(token, 'the dashboard should persist a superuser token').toBeTruthy();

    // Request logging is asynchronous (queued writes to auxiliary.db); poll the
    // API the logs page uses until the health request is visible.
    await expect
      .poll(
        async () => {
          const response = await page.request.get('/api/logs?page=1&perPage=20', {
            headers: { Authorization: token },
          });
          if (!response.ok()) {
            return false;
          }
          const body = await response.json();
          const items = Array.isArray(body.items) ? body.items : [];
          return items.some(
            (item) =>
              item?.data?.url === '/api/health' ||
              String(item?.message || '').includes('/api/health')
          );
        },
        {
          message: 'GET /api/health should be persisted by the request logger',
          timeout: 15_000,
        }
      )
      .toBe(true);

    const logsResponsePromise = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === '/api/logs' &&
        response.request().method() === 'GET'
    );
    await page.locator('.app-main-nav a[href="#/logs"]').click();
    const logsResponse = await logsResponsePromise;
    expect(
      logsResponse.status(),
      `GET ${logsResponse.url()} should return the request log`
    ).toBe(200);

    const logsPage = page.locator('.page-logs');
    await expect(logsPage).toBeVisible({ timeout: 15_000 });
    await expect(logsPage).toContainText('GET /api/health', { timeout: 15_000 });
    await expect(logsPage).toContainText('status: 200');

    await monitor.expectClean('logs');
  });
});

test.describe('Ferrobase API used by the UI', () => {
  test('serves the health endpoint used by the UI bootstrap', async ({ request }) => {
    const response = await request.get('/api/health', { failOnStatusCode: false });
    expect(response.status()).toBe(200);
    const body = await response.json();
    expect(body.code).toBe(200);
    expect(body.message).toBe('API is healthy.');
  });
});
