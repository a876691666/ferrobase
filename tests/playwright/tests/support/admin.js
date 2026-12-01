// Shared helpers for the Ferrobase admin-UI Playwright suite.
//
// The helpers assume a live Ferrobase server (see run-local.mjs) with the
// PocketBase v0.42.3 dashboard at FERROBASE_UI_PATH and a superuser created
// from FERROBASE_SUPERUSER_EMAIL/FERROBASE_SUPERUSER_PASSWORD.
const { expect } = require('@playwright/test');

const UI_PATH = process.env.FERROBASE_UI_PATH || '/_/';
const SUPERUSER_EMAIL = process.env.FERROBASE_SUPERUSER_EMAIL || 'ui@example.com';
const SUPERUSER_PASSWORD = process.env.FERROBASE_SUPERUSER_PASSWORD || 'ui-pass-123';

/** Unique, slug-safe name for collections/users/backups created by a test. */
function uniqueName(prefix) {
  return `${prefix}_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 6)}`;
}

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

/** Returns the Authorization header for the logged-in superuser. */
async function superuserHeaders(page) {
  const token = await superuserToken(page);
  if (!token) {
    throw new Error('the dashboard did not persist a superuser token');
  }
  return { Authorization: token };
}

/**
 * Adds one field to an open collection-upsert modal.
 *
 * `kind` is the visible type label in the dashboard field menu ("Plain text",
 * "File", ...). The dashboard inserts the new field just before the system
 * `created`/`updated` fields, so the freshly added name input is always the
 * third from the end.
 */
async function addCollectionField(page, modal, kind, name) {
  const nameInputs = modal.locator('input[name^="fields."][name$=".name"]');
  const before = await nameInputs.count();

  await modal.getByRole('button', { name: 'New field', exact: true }).click();
  await page.getByRole('button', { name: kind, exact: true }).last().click();

  // The dashboard inserts the new field before the system created/updated
  // fields, so its name input is the third from the end (index before - 2).
  await expect(nameInputs).toHaveCount(before + 1, { timeout: 5_000 });
  const newField = nameInputs.nth(before - 2);
  await expect(newField).toHaveValue(/^(text|file|editor)$/);
  await newField.fill(name);
}

/**
 * Creates a base collection through the real dashboard modal and returns the
 * `POST /api/collections` response body.
 *
 * `fields` is an array of `{ kind, name }` entries, e.g.
 * `[{ kind: 'Plain text', name: 'title' }, { kind: 'File', name: 'attachment' }]`.
 */
async function createCollectionViaUI(page, { name, fields = [] }) {
  await page.goto(`${UI_PATH}#/collections`);
  await expect(page.locator('.collections-list')).toBeVisible({ timeout: 15_000 });
  await page.getByRole('button', { name: 'New collection', exact: true }).click();

  const modal = page.locator('.modal.collection-upsert-modal');
  await expect(modal).toBeVisible();
  await modal.locator('input[name="name"]').fill(name);

  for (const field of fields) {
    await addCollectionField(page, modal, field.kind, field.name);
  }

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
  const bodyText = await createResponse.text();
  expect(
    createResponse.status(),
    `POST ${createResponse.url()} should create the collection; body: ${bodyText}`
  ).toBe(200);

  const created = JSON.parse(bodyText);
  expect(created.name).toBe(name);
  await expect(modal).toBeHidden();

  // Creating a collection redirects the dashboard to its records page.
  await expect(page).toHaveURL(new RegExp(`#/collections\\?collection=${name}`));
  await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });
  return created;
}

/**
 * Best-effort collection cleanup; returns null instead of throwing so a cleanup
 * problem can never mask the assertion that failed.
 */
async function deleteCollection(page, name) {
  try {
    const headers = await superuserHeaders(page);
    return await page.request.delete(`/api/collections/${name}`, { headers });
  } catch {
    return null;
  }
}

/** Opens a collection's records page and waits for its table. */
async function openCollectionRecords(page, name) {
  await page.goto(`${UI_PATH}#/collections?collection=${name}`);
  // `goto` to the same URL/hash is a no-op in the SPA; force a data reload so
  // records seeded through the API after the modal closed are visible.
  await page.reload();
  await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });
}

/** Creates a record directly through the superuser API (test setup only). */
async function createRecordViaApi(page, collectionName, data) {
  const headers = await superuserHeaders(page);
  const response = await page.request.post(
    `/api/collections/${collectionName}/records`,
    { headers, data }
  );
  const bodyText = await response.text();
  expect(
    response.status(),
    `POST /api/collections/${collectionName}/records should seed a record; body: ${bodyText}`
  ).toBe(200);
  return JSON.parse(bodyText);
}

module.exports = {
  UI_PATH,
  SUPERUSER_EMAIL,
  SUPERUSER_PASSWORD,
  uniqueName,
  watchBrowserErrors,
  login,
  superuserToken,
  superuserHeaders,
  createCollectionViaUI,
  deleteCollection,
  openCollectionRecords,
  createRecordViaApi,
};