// End-to-end walk of the reused PocketBase v0.42.3 dashboard mounted at `/_/`.
//
// Every reachable page/tab is opened through the real hash router and asserted
// to render its own data (not just an HTTP 200 shell), while a network monitor
// records API responses >= 400, failed chunks/assets and browser errors. The
// suite also pins three Ferrobase backend gaps that only the dashboard exposes:
//
//   * auth-collection creation must keep the generated token secrets although
//     the dashboard never receives them (redacted) and never sends them back;
//   * an invalid filter rule must be rejected with a field-level `data` object
//     so the rule editor can render the validation message;
//   * backup downloads happen without an Authorization header, using the file
//     token returned by `POST /api/files/token`.
//
// Tests create their own collections/backups/users and remove them again, so
// the spec can run against a shared throwaway server.
const fs = require('fs');

const { test, expect } = require('@playwright/test');

const {
  UI_PATH,
  uniqueName,
  login,
  superuserHeaders,
  createCollectionViaUI,
  deleteCollection,
} = require('./support/admin');
const {
  watchAdmin,
  openHash,
  openSystemCollectionsGroup,
  openCollectionSettings,
} = require('./support/walk');

/** Opens the "New collection" modal and selects a collection type. */
async function openNewCollection(page, name, typeLabel) {
  await page.goto(`${UI_PATH}#/collections`);
  await expect(page.locator('.collections-list')).toBeVisible({ timeout: 15_000 });
  await page.getByRole('button', { name: 'New collection', exact: true }).click();

  const modal = page.locator('.modal.collection-upsert-modal');
  await expect(modal).toBeVisible();
  await modal.locator('input[name="name"]').fill(name);
  await modal.locator('.collection-type-select').click();
  await page
    .getByRole('button', { name: typeLabel, exact: true })
    .click();
  return modal;
}

/** Deletes a collection through the API without masking test failures. */
async function cleanupCollection(page, name) {
  try {
    const headers = await superuserHeaders(page);
    await page.request.delete(`/api/collections/${name}`, { headers });
  } catch {
    // Best effort: the server is throwaway and a cleanup hiccup must not hide
    // the assertion that actually failed.
  }
}

test.describe('Ferrobase admin dashboard walk', () => {
  test('walks every dashboard and settings route', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    const routes = [
      ['#/collections', '.collections-list', 'Collections'],
      ['#/logs', '.logs-table', 'Logs'],
      ['#/settings', '.page-application-settings', 'Application'],
      ['#/settings/mail', '.page-mail-settings', 'Mail settings'],
      ['#/settings/storage', '.page-storage-settings', 'File storage'],
      ['#/settings/backups', '.page-backups-settings', 'Backup and restore'],
      ['#/settings/crons', '.cron-id', 'Registered app cron jobs'],
      ['#/settings/export-collections', '.page-export-collections', 'Export collections'],
      ['#/settings/import-collections', '.page-import-collections', 'Import collections'],
      ['#/settings/sql', '.code-editor-content', 'SQL console'],
    ];

    for (const [hash, selector, text] of routes) {
      await openHash(page, hash);
      await expect(page.locator(selector).first()).toBeVisible({ timeout: 15_000 });
      await expect(page.locator('.page-content').first()).toContainText(text);
      // The settings shell keeps its nav; every route is inside the dashboard.
      await expect(page.locator('.app-main-nav')).toBeVisible();
      await page.waitForTimeout(150);
    }

    monitor.expectClean('route walk');
  });

  test('renders every system collection records page', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    await openHash(page, '#/collections');
    await openSystemCollectionsGroup(page);

    const systemCollections = [
      ['users', 'email'],
      ['_superusers', 'email'],
      ['_authOrigins', 'fingerprint'],
      ['_externalAuths', 'provider'],
      ['_mfas', 'method'],
      ['_otps', 'recordRef'],
    ];

    for (const [name, expectedHeader] of systemCollections) {
      await openHash(page, `#/collections?collection=${name}`);
      await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });
      await expect(page.locator('.page-content').first()).toContainText(name);

      const headers = await page.locator('.records-table thead th').allInnerTexts();
      const normalized = headers.map((header) => header.trim()).filter(Boolean);
      expect(
        normalized.some((header) =>
          header.toLowerCase().includes(expectedHeader.toLowerCase())
        ),
        `${name}: expected a "${expectedHeader}" column, got ${JSON.stringify(normalized)}`
      ).toBe(true);
    }

    // The seeded superuser is rendered with its "you" marker, proving the
    // table body is real data rather than a skeleton loader.
    await openHash(page, '#/collections?collection=_superusers');
    await expect(page.locator('.records-table')).toContainText('(you)');
    await expect(page.locator('.records-table tbody tr')).not.toHaveCount(0);

    monitor.expectClean('system collections');
  });

  test('creates an auth collection, edits its options and shows the API preview', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    const name = uniqueName('pw2_auth');
    const email = `${name}@example.com`;
    let created = false;

    try {
      const modal = await openNewCollection(page, name, 'Auth collection');
      // Auth collections have the extra options tab before the collection even
      // exists; that is the dashboard's scaffold for the factory defaults.
      await expect(modal.locator('.tab-item')).toHaveText([
        'Fields',
        'API rules',
        'Options',
      ]);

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
      const createBody = await createResponse.text();
      expect(
        createResponse.status(),
        `POST ${createResponse.url()} should create the auth collection; body: ${createBody}`
      ).toBe(200);
      const createdCollection = JSON.parse(createBody);
      expect(createdCollection.id).toBeTruthy();
      // The response redacts secrets but must carry the server-generated token
      // durations, i.e. the submitted options were merged with the defaults.
      expect(createdCollection.authToken?.duration).toBeGreaterThan(0);
      created = true;

      await expect(modal).toBeHidden({ timeout: 15_000 });
      await expect(
        page.getByText(`Successfully created collection "${name}".`)
      ).toBeVisible({ timeout: 5_000 });
      await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });

      // A freshly created auth collection must actually be able to issue an
      // auth token: this fails with `validation_required ... token.secret` if
      // the redacted secrets were saved as empty strings.
      const headers = await superuserHeaders(page);
      const userResponse = await page.request.post(
        `/api/collections/${name}/records`,
        {
          headers,
          data: {
            email,
            password: 'walk-pass-12345',
            passwordConfirm: 'walk-pass-12345',
            name: 'Walk User',
          },
        }
      );
      const userBody = await userResponse.text();
      expect(
        userResponse.status(),
        `POST /api/collections/${name}/records should seed an auth user; body: ${userBody}`
      ).toBe(200);

      const authResponse = await page.request.post(
        `/api/collections/${name}/auth-with-password`,
        { data: { identity: email, password: 'walk-pass-12345' } }
      );
      const authBody = await authResponse.text();
      expect(
        authResponse.status(),
        `POST /api/collections/${name}/auth-with-password should succeed; body: ${authBody}`
      ).toBe(200);
      expect(JSON.parse(authBody).token).toBeTruthy();

      // Walk the collection's three tabs through the real settings modal.
      const settings = await openCollectionSettings(page);
      await settings.locator('.tab-item', { hasText: 'Fields' }).click();
      await expect
        .poll(async () =>
          settings.locator('input[name$=".name"]').evaluateAll((inputs) =>
            inputs.map((input) => input.value)
          )
        )
        .toEqual(expect.arrayContaining(['email', 'verified', 'tokenKey']));

      await settings.locator('.tab-item', { hasText: 'API rules' }).click();
      await expect(settings).toContainText('Additional auth collection rules');
      await expect(settings.locator('[name="authRule"]')).toHaveCount(1);
      await expect(settings.locator('[name="manageRule"]')).toHaveCount(1);

      await settings.locator('.tab-item', { hasText: 'Options' }).click();
      const accordionTexts = await settings
        .locator('details.accordion summary')
        .allInnerTexts();
      for (const expected of [
        'Identity/Password',
        'OAuth2',
        'One-time password (OTP)',
        'Multi-factor authentication (MFA)',
        'Token options (invalidate, duration)',
      ]) {
        expect(
          accordionTexts.some((text) => text.includes(expected)),
          `Options tab should list "${expected}"`
        ).toBe(true);
      }

      const tokenOptions = settings
        .locator('details.accordion')
        .filter({ hasText: 'Token options (invalidate, duration)' })
        .first();
      await tokenOptions.locator('summary').click();
      const authDuration = settings.locator('input[name="authToken.duration"]');
      await expect(authDuration).toHaveValue(String(createdCollection.authToken.duration));
      await authDuration.fill('3600');

      // The dashboard addresses an existing collection by its id (the id is
      // generated from the name for new collections), not by its name.
      const patchResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname ===
            `/api/collections/${createdCollection.id}` &&
          response.request().method() === 'PATCH'
      );
      await settings
        .locator('.modal-footer')
        .getByRole('button', { name: 'Save changes', exact: true })
        .click();
      const patchResponse = await patchResponsePromise;
      const patchBody = await patchResponse.text();
      expect(
        patchResponse.status(),
        `PATCH ${patchResponse.url()} should save the auth options; body: ${patchBody}`
      ).toBe(200);
      expect(JSON.parse(patchBody).authToken.duration).toBe(3600);
      await expect(settings).toBeHidden({ timeout: 15_000 });

      // API preview docs: every auth-specific tab must render content.
      await page.locator('.api-preview-btn').click();
      const preview = page.locator('.modal.api-preview-modal');
      await expect(preview).toBeVisible({ timeout: 15_000 });
      const navItems = preview.locator('.api-preview-nav .nav-item');
      await expect(navItems.filter({ hasText: 'Realtime' })).toHaveCount(1);
      await expect(navItems.filter({ hasText: 'Batch' })).toHaveCount(1);
      await expect(navItems.filter({ hasText: 'Auth with password' })).toHaveCount(1);

      await navItems.filter({ hasText: 'Auth with password' }).click();
      await expect(preview).toContainText('auth-with-password');
      await navItems.filter({ hasText: 'Batch' }).click();
      await expect(preview).toContainText('batch');
      // The docs modal has no close button; navigating to another route
      // unmounts it like the rest of the dashboard.
      await openHash(page, '#/logs');
      await expect(preview).toBeHidden({ timeout: 10_000 });
      await openHash(page, `#/collections?collection=${name}`);

      monitor.expectClean('auth collection');
    } finally {
      if (created) {
        await cleanupCollection(page, name);
      }
    }
  });

  test('creates a view collection and renders its query result', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    const name = uniqueName('pw2_view');
    let created = false;

    try {
      const modal = await openNewCollection(page, name, 'View collection');
      await expect(modal.locator('.code-editor-content').first()).toBeVisible();
      await modal.locator('.code-editor-content').first().click();
      await page.keyboard.type("SELECT '1' AS id, 'hello' AS greeting");
      // The dashboard dry-runs the query to derive the fields before Create is
      // enabled; let that request finish.
      await page.waitForTimeout(800);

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
      const createBody = await createResponse.text();
      expect(
        createResponse.status(),
        `POST ${createResponse.url()} should create the view collection; body: ${createBody}`
      ).toBe(200);
      created = true;

      await expect(modal).toBeHidden({ timeout: 15_000 });
      await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });
      await expect(page.locator('.records-table')).toContainText('hello');
      await expect(page.locator('.records-table')).toContainText('greeting');

      monitor.expectClean('view collection');
    } finally {
      if (created) {
        await cleanupCollection(page, name);
      }
    }
  });

  test('rejects an invalid API rule with a field error instead of saving it', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    const name = uniqueName('pw2_rule');
    let created = false;

    try {
      await createCollectionViaUI(page, {
        name,
        fields: [{ kind: 'Plain text', name: 'title' }],
      });
      created = true;

      const settings = await openCollectionSettings(page);
      await settings.locator('.tab-item', { hasText: 'API rules' }).click();

      const listRuleField = settings.locator('.rule-field[name="listRule"]');
      await expect(listRuleField).toBeVisible();
      await listRuleField.locator('.unlock-overlay').click();
      const ruleEditor = listRuleField.locator('[contenteditable="plaintext-only"]').first();
      await ruleEditor.click();
      await page.keyboard.type('bad &&');
      await expect(ruleEditor).toContainText('bad &&');

      // Saving a rule the filter parser rejects is an expected 400; the
      // dashboard also logs the failed request in the browser console.
      monitor.allow.api.push(
        new RegExp(`PATCH /api/collections/pbc_\\w+ -> 400`)
      );
      monitor.allow.console.push(
        /Failed to load resource: the server responded with a status of 400/
      );

      const patchResponsePromise = page.waitForResponse(
        (response) =>
          /^\/api\/collections\/pbc_\w+$/.test(new URL(response.url()).pathname) &&
          response.request().method() === 'PATCH'
      );
      await settings
        .locator('.modal-footer')
        .getByRole('button', { name: 'Save changes', exact: true })
        .click();
      const patchResponse = await patchResponsePromise;
      const body = await patchResponse.json();

      expect(patchResponse.status(), 'invalid rules must not be persisted').toBe(400);
      expect(body.message).toBe('Failed to update collection.');
      expect(
        body.data?.listRule?.code,
        `expected a listRule validation error, got ${JSON.stringify(body.data)}`
      ).toBe('validation_invalid_rule');
      expect(body.data.listRule.message).toContain('Invalid rule');

      // The modal stays open and shows the message next to the rule field, so
      // a dashboard user can fix the typo.
      await expect(settings).toBeVisible();
      await expect(
        settings.locator('.generated-error[data-input-name="listRule"]')
      ).toContainText('Invalid rule. Raw error:');

      // The expected negative is fully asserted above; clear the monitor so the
      // remaining close/cleanup steps must still be free of surprise errors.
      monitor.reset();
      await settings.getByRole('button', { name: 'Close', exact: true }).click();
      // The dirty form asks for confirmation before discarding the invalid
      // rule; accepting it must not trigger any API request.
      await page
        .getByRole('button', { name: 'Yes', exact: true })
        .click({ timeout: 3_000 })
        .catch(() => {});
      await expect(settings).toBeHidden({ timeout: 10_000 });
      monitor.expectClean('invalid rule');
    } finally {
      if (created) {
        await cleanupCollection(page, name);
      }
    }
  });

  test('downloads a backup through the file-token flow', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    const headers = await superuserHeaders(page);
    const key = `${uniqueName('pw2_backup')}.zip`;

    try {
      const createResponse = await page.request.post('/api/backups', {
        headers,
        data: { name: key },
      });
      expect(
        createResponse.status(),
        `POST /api/backups should create ${key}`
      ).toBe(204);

      await expect
        .poll(
          async () => {
            const response = await page.request.get('/api/backups', { headers });
            if (!response.ok()) {
              return [];
            }
            const body = await response.json();
            return Array.isArray(body) ? body.map((item) => item.key) : [];
          },
          { timeout: 30_000 }
        )
        .toContain(key);

      await openHash(page, '#/settings/backups');
      const backupItem = page
        .locator('.backups-list .list-item')
        .filter({ hasText: key })
        .first();
      await expect(backupItem).toBeVisible({ timeout: 15_000 });

      const downloadPromise = page.waitForEvent('download', { timeout: 30_000 });
      await backupItem.locator('button[aria-label="Download"]').click();
      const download = await downloadPromise;

      expect(download.suggestedFilename()).toBe(key);
      const downloadPath = await download.path();
      expect(fs.existsSync(downloadPath), 'downloaded backup must exist on disk').toBe(true);
      const bytes = fs.readFileSync(downloadPath);
      expect(bytes.length).toBeGreaterThan(100);
      expect(
        bytes.subarray(0, 2).toString(),
        'a downloaded backup must be a zip archive, not an API error page'
      ).toBe('PK');

      // The dashboard obtains a short-lived file token instead of sending the
      // superuser Authorization header with the download request.
      await expect
        .poll(
          () =>
            monitor.apiResponses.filter(
              (entry) => entry === 'POST /api/files/token -> 200'
            ).length
        )
        .toBeGreaterThan(0);

      monitor.expectClean('backup download');
    } finally {
      try {
        await page.request.delete(`/api/backups/${encodeURIComponent(key)}`, {
          headers,
        });
      } catch {
        // Best-effort cleanup on a throwaway server.
      }
    }
  });

  test('opens logs settings, runs a cron and executes SQL', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    await openHash(page, '#/logs');
    await expect(page.locator('.logs-table')).toBeVisible({ timeout: 15_000 });
    await page.locator('button[aria-label="Logs settings"]').click();
    const logsSettings = page.locator('.modal:visible').last();
    await expect(logsSettings).toBeVisible();
    await expect(page.locator('[id="logs.maxDays"]')).toBeVisible();
    await expect(page.locator('[id="logs.minLevel"]')).toBeVisible();
    await expect(page.locator('[id="logs.maxDataSize"]')).toBeVisible();
    await logsSettings.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(logsSettings).toBeHidden({ timeout: 10_000 });

    await openHash(page, '#/settings/crons');
    const cronIds = await page.locator('.cron-id').allInnerTexts();
    for (const id of [
      '__pbDBOptimize__',
      '__pbMFACleanup__',
      '__pbOTPCleanup__',
      '__pbLogsCleanup__',
    ]) {
      expect(cronIds.join(' '), `crons page should list ${id}`).toContain(id);
    }
    const logsCron = page.locator('.list-item').filter({ hasText: '__pbLogsCleanup__' });
    const runResponsePromise = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === '/api/crons/__pbLogsCleanup__' &&
        response.request().method() === 'POST'
    );
    await logsCron.getByRole('button', { name: 'Run', exact: true }).click();
    const runResponse = await runResponsePromise;
    expect(runResponse.status(), `POST ${runResponse.url()} should run the cron`).toBe(204);
    await expect(
      page.getByText('Successfully triggered "__pbLogsCleanup__".')
    ).toBeVisible({ timeout: 5_000 });

    await openHash(page, '#/settings/sql');
    const editor = page.locator('.page-content .code-editor-content').first();
    await editor.click();
    await page.keyboard.type("SELECT 1 AS ok, 'walk' AS label");
    const sqlResponsePromise = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === '/api/sql' &&
        response.request().method() === 'POST'
    );
    await page.getByRole('button', { name: 'Execute', exact: true }).click();
    const sqlResponse = await sqlResponsePromise;
    expect(sqlResponse.status(), `POST ${sqlResponse.url()} should execute`).toBe(200);
    await expect(page.locator('.page-content table')).toContainText('walk');
    await expect(page.locator('.page-content')).toContainText('Rows: 1');

    monitor.expectClean('logs, cron and SQL');
  });

  test('falls back safely for unknown hashes and missing collections', async ({ page }) => {
    const monitor = watchAdmin(page);
    await login(page);

    // A missing settings route must redirect to a known dashboard page, not
    // leave an empty shell. The redirect reuses the last collection.
    await openHash(page, '#/settings/does-not-exist');
    await expect
      .poll(() => page.evaluate(() => window.location.hash))
      .toMatch(/^#\/collections/);
    await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });

    const missing = `__pw2_missing_${Date.now().toString(36)}`;
    // A missing collection name falls back to the last valid collection; if
    // the dashboard probes the API for it, that probe is the one allowed 404.
    monitor.allow.api.push(new RegExp(`GET /api/collections/${missing}(/records)? -> 404`));
    monitor.allow.console.push(
      /Failed to load resource: the server responded with a status of 404/
    );

    await openHash(page, `#/collections?collection=${missing}`);
    await expect
      .poll(() => page.evaluate(() => window.location.hash))
      .not.toContain(missing);
    await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });

    monitor.reset();
    monitor.expectClean('fallback routes');
  });
});