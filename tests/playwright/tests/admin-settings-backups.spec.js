// Settings and backups coverage for the reused PocketBase v0.42.3 dashboard.
//
// Both flows write server state, so every test restores the state it changes
// and never relies on an external network:
//   - settings: saves a unique application name, reloads the page, verifies the
//     value through GET /api/settings, then restores the original name;
//   - backups: triggers "Initialize new backup" through the UI, verifies the
//     new zip appears in the list (and after a reload), then deletes it.
const { test, expect } = require('@playwright/test');

const {
  UI_PATH,
  uniqueName,
  watchBrowserErrors,
  login,
  superuserHeaders,
} = require('./support/admin');

test.describe('Ferrobase admin settings and backups', () => {
  test('edits, saves and persists the application name', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);
    await page.goto(`${UI_PATH}#/settings`);

    const appNameInput = page.locator('[id="meta.appName"]');
    await expect(appNameInput).toBeVisible({ timeout: 15_000 });
    const originalName = await appNameInput.inputValue();
    const newName = `PW2 App ${uniqueName('name')}`;

    try {
      await appNameInput.fill(newName);

      const patchResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname === '/api/settings' &&
          response.request().method() === 'PATCH'
      );
      await page
        .locator('.page-application-settings')
        .getByRole('button', { name: 'Save changes', exact: true })
        .click();

      const patchResponse = await patchResponsePromise;
      const patchBody = await patchResponse.text();
      expect(
        patchResponse.status(),
        `PATCH ${patchResponse.url()} should save the settings; body: ${patchBody}`
      ).toBe(200);
      const saved = JSON.parse(patchBody);
      expect(saved.meta.appName).toBe(newName);

      await expect(
        page.getByText('Successfully saved application settings.')
      ).toBeVisible({ timeout: 5_000 });

      // "Persistence" for the UI: a hard reload re-fetches GET /api/settings
      // and must show the saved name in the input.
      await page.reload();
      await expect(page.locator('[id="meta.appName"]')).toHaveValue(newName, {
        timeout: 15_000,
      });

      // And the value survives outside this document's state, in the API the
      // dashboard reads on every load.
      const headers = await superuserHeaders(page);
      const getResponse = await page.request.get('/api/settings', { headers });
      expect(getResponse.status()).toBe(200);
      expect((await getResponse.json()).meta.appName).toBe(newName);

      await monitor.expectClean('settings save');
    } finally {
      // Restore the pre-test name so the shared server is left as we found it.
      if (originalName !== newName) {
        try {
          const headers = await superuserHeaders(page);
          await page.request.patch('/api/settings', {
            headers,
            data: { meta: { appName: originalName } },
          });
        } catch {
          test.info().annotations.push({
            type: 'cleanup',
            description: 'Failed to restore the original application name',
          });
        }
      }
    }
  });

  test('lists backups and creates one through the UI', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);
    await page.goto(`${UI_PATH}#/settings/backups`);

    const backupsPage = page.locator('.page-backups-settings');
    await expect(backupsPage).toBeVisible({ timeout: 15_000 });

    // The create button is part of the page; the list itself is refreshed
    // after the POST below. (The empty-state node stays in the DOM but hidden,
    // so an `.or()` wait would be ambiguous.)
    const newBackupButton = page.getByRole('button', {
      name: 'Initialize new backup',
      exact: true,
    });
    await expect(newBackupButton).toBeEnabled({ timeout: 15_000 });

    let createdKey = null;
    try {
      await newBackupButton.click();

      const modal = page.locator('.modal.backup-create-modal');
      await expect(modal).toBeVisible();
      await expect(modal).toContainText('Initialize new backup');

      const createResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname === '/api/backups' &&
          response.request().method() === 'POST'
      );
      // Leave the optional backup name empty: the dashboard documents this as
      // "Leave empty to autogenerate", and that is the normal UI flow.
      await modal.getByRole('button', { name: 'Start backup', exact: true }).click();

      const createResponse = await createResponsePromise;
      const createBody = await createResponse.text();
      // PocketBase v0.42 returns 204 with no body; the dashboard refreshes the
      // list afterwards.
      expect(
        createResponse.status(),
        `POST ${createResponse.url()} should create a backup; body: ${createBody}`
      ).toBe(204);

      await expect(modal).toBeHidden({ timeout: 15_000 });
      const headers = await superuserHeaders(page);
      await expect
        .poll(
          async () => {
            const response = await page.request.get('/api/backups', { headers });
            if (!response.ok()) {
              return [];
            }
            const body = await response.json();
            return Array.isArray(body) ? body : [];
          },
          { timeout: 15_000 }
        )
        .not.toHaveLength(0);
      const backups = await (
        await page.request.get('/api/backups', { headers })
      ).json();
      const created = backups
        .filter((item) => String(item?.key || '').endsWith('.zip'))
        .sort((a, b) => String(b.created).localeCompare(String(a.created)))[0];
      expect(created, 'the created backup should be listed by the API').toBeTruthy();
      createdKey = created.key;
      await expect(
        page.locator(`.backup-name[title="${createdKey}"]`)
      ).toBeVisible({ timeout: 15_000 });

      // The list is API-backed: survive a reload too.
      await page.reload();
      await expect(
        page.locator(`.backup-name[title="${createdKey}"]`)
      ).toBeVisible({ timeout: 15_000 });

      await monitor.expectClean('backups');
    } finally {
      if (createdKey) {
        let deleted = null;
        try {
          const headers = await superuserHeaders(page);
          deleted = await page.request.delete(
            `/api/backups/${encodeURIComponent(createdKey)}`,
            { headers }
          );
        } catch {
          // Fall through to the annotation below.
        }
        if (!deleted || !deleted.ok()) {
          test.info().annotations.push({
            type: 'cleanup',
            description: `Failed to delete backup ${createdKey}: HTTP ${deleted?.status() ?? 'request failed'}`,
          });
        }
      }
    }
  });
});