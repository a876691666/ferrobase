// Collection/record CRUD and file upload coverage for the admin dashboard.
//
// The record-create test intentionally asserts the normal UI flow (leave the
// optional record id empty and click Create). Ferrobase currently rejects that
// with a 400 because `POST /api/collections/{c}/records` only autogenerates an
// id when the `id` key is absent, while the dashboard always submits
// `"id": ""`. The test keeps the intended assertion and reports the gap
// instead of weakening it.
//
// The edit/delete and file-upload tests seed a record through the superuser API
// so they can still cover the rest of the modal, including multipart upload;
// see README.md for the exact backend gap.
const { test, expect } = require('@playwright/test');

const {
  uniqueName,
  watchBrowserErrors,
  login,
  superuserHeaders,
  createCollectionViaUI,
  deleteCollection,
  openCollectionRecords,
  createRecordViaApi,
} = require('./support/admin');

test.describe('Ferrobase admin collection and record CRUD', () => {
  test('creates a collection and a record through the UI', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const name = uniqueName('ui_crud');
    const title = `record ${name}`;
    let created = false;

    try {
      await createCollectionViaUI(page, {
        name,
        fields: [{ kind: 'Plain text', name: 'title' }],
      });
      created = true;

      // Page-level console cleanliness is asserted before the known create gap.
      await monitor.expectClean('record page');

      await page.getByRole('button', { name: 'New record', exact: true }).first().click();

      const modal = page.locator('.modal.record-upsert-modal');
      await expect(modal).toBeVisible();
      await expect(modal).toContainText('Create');
      await modal.locator('textarea[name="title"]').fill(title);

      const createResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname === `/api/collections/${name}/records` &&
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
        `POST ${createResponse.url()} should create a record from the admin UI; body: ${createBody}`
      ).toBe(200);

      // Only asserted once the API call succeeds.
      const record = JSON.parse(createBody);
      expect(record.title).toBe(title);
      await expect(modal).toBeHidden();
      await expect(page.locator('.records-table')).toContainText(title);

      await monitor.expectClean('record create');
    } finally {
      if (created) {
        const deleted = await deleteCollection(page, name);
        if (!deleted || !deleted.ok()) {
          test.info().annotations.push({
            type: 'cleanup',
            description: `Failed to delete ${name}: HTTP ${deleted?.status() ?? 'request failed'}`,
          });
        }
      }
    }
  });

  test('edits and deletes a record through the UI', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const name = uniqueName('ui_edit');
    const seededTitle = `seed ${name}`;
    const editedTitle = `edited ${name}`;
    let created = false;

    try {
      await createCollectionViaUI(page, {
        name,
        fields: [{ kind: 'Plain text', name: 'title' }],
      });
      created = true;

      // Setup through the API, because the UI create path is blocked by the
      // empty-id gap asserted in the previous test.
      const record = await createRecordViaApi(page, name, { title: seededTitle });
      await openCollectionRecords(page, name);

      await expect(page.locator('.records-table')).toContainText(seededTitle, {
        timeout: 15_000,
      });
      const row = page.locator('.records-table tbody tr').first();
      await expect(row).toContainText(seededTitle);
      await row.click();

      const modal = page.locator('.modal.record-upsert-modal');
      await expect(modal).toBeVisible();
      await expect(modal).toContainText('Edit');
      await modal.locator('textarea[name="title"]').fill(editedTitle);

      const updateResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname ===
            `/api/collections/${name}/records/${record.id}` &&
          response.request().method() === 'PATCH'
      );
      await modal
        .locator('.modal-footer')
        .getByRole('button', { name: 'Save changes', exact: true })
        .click();

      const updateResponse = await updateResponsePromise;
      const updateBody = await updateResponse.text();
      expect(
        updateResponse.status(),
        `PATCH ${updateResponse.url()} should update the record; body: ${updateBody}`
      ).toBe(200);
      expect(JSON.parse(updateBody).title).toBe(editedTitle);

      await expect(modal).toBeHidden();
      await expect(page.locator('.records-table tbody tr').first()).toContainText(
        editedTitle
      );

      // Select the row through its label (the checkbox itself is covered by
      // the label, which is how a real user toggles it), open the bulk bar and
      // confirm the dashboard's delete dialog.
      await page.locator('.records-table tbody tr').first().locator('label').first().click();
      const bulkbar = page.locator('.records-bulkbar');
      await expect(bulkbar).toBeVisible();
      await expect(bulkbar).toContainText('Selected 1 record');
      await bulkbar.getByRole('button', { name: 'Delete', exact: true }).click();

      const confirm = page.locator('.modal:visible').filter({
        hasText: 'Do you really want to delete the selected records?',
      });
      await expect(confirm).toBeVisible();

      const deleteResponsePromise = page.waitForResponse(
        (response) =>
          response.url().includes(`/api/collections/${name}/records/`) &&
          response.request().method() === 'DELETE'
      );
      await confirm.getByRole('button', { name: 'Yes', exact: true }).click();

      const deleteResponse = await deleteResponsePromise;
      expect(
        deleteResponse.status(),
        `DELETE ${deleteResponse.url()} should remove the record`
      ).toBe(204);
      await expect(page.locator('.records-table')).toContainText('No records found.');

      await monitor.expectClean('record edit/delete');
    } finally {
      if (created) {
        const deleted = await deleteCollection(page, name);
        if (!deleted || !deleted.ok()) {
          test.info().annotations.push({
            type: 'cleanup',
            description: `Failed to delete ${name}: HTTP ${deleted?.status() ?? 'request failed'}`,
          });
        }
      }
    }
  });

  test('uploads a file through the record form and downloads it', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const name = uniqueName('ui_file');
    const payload = `ferrobase file upload ${name}`;
    let created = false;

    try {
      const collection = await createCollectionViaUI(page, {
        name,
        fields: [
          { kind: 'Plain text', name: 'title' },
          { kind: 'File', name: 'attachment' },
        ],
      });
      created = true;

      const record = await createRecordViaApi(page, name, { title: `seed ${name}` });
      await openCollectionRecords(page, name);
      await expect(page.locator('.records-table')).toContainText(`seed ${name}`, {
        timeout: 15_000,
      });
      await page.locator('.records-table tbody tr').first().click();

      const modal = page.locator('.modal.record-upsert-modal');
      await expect(modal).toBeVisible();
      await expect(modal).toContainText('Edit');

      const fileInput = modal.locator('input[type="file"]');
      await expect(fileInput).toHaveCount(1);
      await fileInput.setInputFiles({
        name: 'payload.txt',
        mimeType: 'text/plain',
        buffer: Buffer.from(payload),
      });

      const updateResponsePromise = page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname ===
            `/api/collections/${name}/records/${record.id}` &&
          response.request().method() === 'PATCH'
      );
      await modal
        .locator('.modal-footer')
        .getByRole('button', { name: 'Save changes', exact: true })
        .click();

      const updateResponse = await updateResponsePromise;
      const updateBody = await updateResponse.text();
      expect(
        updateResponse.status(),
        `PATCH ${updateResponse.url()} should upload the file; body: ${updateBody}`
      ).toBe(200);

      const updated = JSON.parse(updateBody);
      const filename = Array.isArray(updated.attachment)
        ? updated.attachment[0]
        : updated.attachment;
      expect(filename, 'the saved record must reference the uploaded file').toMatch(
        /payload.*\.txt$/
      );

      await expect(modal).toBeHidden();
      const attachmentCell = page.locator(
        '.records-table td[data-name="attachment"]'
      ).first();
      await expect(attachmentCell.locator('button')).toHaveAttribute(
        'title',
        `Download ${filename}`
      );

      // The file must be actually readable from the storage endpoint, not just
      // referenced by name in the record.
      const headers = await superuserHeaders(page);
      const download = await page.request.get(
        `/api/files/${collection.id}/${record.id}/${filename}`,
        { headers }
      );
      expect(
        download.status(),
        `GET /api/files/${collection.id}/${record.id}/${filename} should return the upload`
      ).toBe(200);
      expect(await download.text()).toBe(payload);

      await monitor.expectClean('file upload');
    } finally {
      if (created) {
        const deleted = await deleteCollection(page, name);
        if (!deleted || !deleted.ok()) {
          test.info().annotations.push({
            type: 'cleanup',
            description: `Failed to delete ${name}: HTTP ${deleted?.status() ?? 'request failed'}`,
          });
        }
      }
    }
  });
});