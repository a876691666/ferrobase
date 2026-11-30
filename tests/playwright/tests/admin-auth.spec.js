// Auth-collection coverage for the users collection.
//
// The PocketBase dashboard has no end-user login page (it only authenticates
// superusers), so this exercises the real auth collection the same way an
// external PocketBase client would: create a user with the superuser token,
// log in with POST /api/collections/users/auth-with-password, then use the
// returned user token to read that user's own record.
const { test, expect } = require('@playwright/test');

const {
  UI_PATH,
  uniqueName,
  watchBrowserErrors,
  login,
  superuserHeaders,
} = require('./support/admin');

test.describe('Ferrobase auth collection', () => {
  test('logs in as a users-collection user and reads the own record', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    const suffix = uniqueName('user').replace(/^user_/, '');
    const email = `pw2_${suffix}@example.com`;
    const password = `pw2-pass-${suffix}`;
    let userId = null;

    try {
      const superuserAuth = await superuserHeaders(page);
      const createResponse = await page.request.post('/api/collections/users/records', {
        headers: superuserAuth,
        data: {
          email,
          password,
          passwordConfirm: password,
          name: `PW2 ${suffix}`,
          verified: true,
        },
      });
      const createBody = await createResponse.text();
      expect(
        createResponse.status(),
        `POST /api/collections/users/records should create the user; body: ${createBody}`
      ).toBe(200);
      const user = JSON.parse(createBody);
      userId = user.id;
      expect(user.email).toBe(email);
      expect(user.password).toBeUndefined();

      const authResponse = await page.request.post(
        '/api/collections/users/auth-with-password',
        { data: { identity: email, password } }
      );
      const authBody = await authResponse.text();
      expect(
        authResponse.status(),
        `POST /api/collections/users/auth-with-password should authenticate the user; body: ${authBody}`
      ).toBe(200);

      const auth = JSON.parse(authBody);
      expect(auth.token, 'user login must return an auth token').toBeTruthy();
      expect(auth.record?.collectionName).toBe('users');
      expect(auth.record?.email).toBe(email);
      expect(auth.record?.password).toBeUndefined();

      // The token must be a real user token, not just a successful response:
      // use it to view the user's own record through the users API.
      const selfResponse = await page.request.get(
        `/api/collections/users/records/${userId}`,
        { headers: { Authorization: auth.token } }
      );
      const selfBody = await selfResponse.text();
      expect(
        selfResponse.status(),
        `GET /api/collections/users/records/${userId} with the user token should succeed; body: ${selfBody}`
      ).toBe(200);
      expect(JSON.parse(selfBody).email).toBe(email);

      await monitor.expectClean('user auth');
    } finally {
      if (userId) {
        let deleted = null;
        try {
          const headers = await superuserHeaders(page);
          deleted = await page.request.delete(
            `/api/collections/users/records/${userId}`,
            { headers }
          );
        } catch {
          // Fall through to the annotation below.
        }
        if (!deleted || !deleted.ok()) {
          test.info().annotations.push({
            type: 'cleanup',
            description: `Failed to delete user ${email}: HTTP ${deleted?.status() ?? 'request failed'}`,
          });
        }
      }
    }
  });

  test('renders the auth collection API preview and realtime docs', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);
    await page.goto(`${UI_PATH}#/collections?collection=users`);
    await expect(page.locator('.records-table')).toBeVisible({ timeout: 15_000 });

    await page.getByText('API preview', { exact: true }).click();
    const modal = page.locator('.modal:visible');
    await expect(modal).toBeVisible({ timeout: 15_000 });

    // The users collection is an auth collection, so the preview includes the
    // auth endpoints as well as the generic record/realtime docs.
    await expect(modal).toContainText('Auth with password');
    await modal.getByRole('button', { name: 'Realtime', exact: true }).click();
    await expect(modal).toContainText('Realtime (users)', { timeout: 15_000 });
    await expect(modal).toContainText(
      'Subscribe to realtime changes via Server-Sent Events (SSE).'
    );

    await monitor.expectClean('auth collection docs');
  });
});
