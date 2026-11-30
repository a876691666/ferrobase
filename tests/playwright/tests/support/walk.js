// Navigation/network helpers for the admin dashboard walk spec.
//
// The v0.42.3 dashboard is a hash-router SPA: navigating by hash does not
// reload the document, so a monitor attached to `page` sees every API request
// and console error emitted while walking. The helpers here deliberately keep
// expected negative responses explicit (`allowApi`/`allowConsole`) instead of
// ignoring whole status classes.
const { expect } = require('@playwright/test');

/**
 * Records the things a dashboard page must not produce: API responses with
 * status >= 400, failed subresource requests (chunks, fonts, images) and
 * browser console/page errors.
 *
 * `ERR_ABORTED` is the dashboard's normal request cancellation (it aborts
 * in-flight lookups when a modal closes or the route changes) and is ignored.
 * Everything else is reported until a test explicitly allows it.
 */
function watchAdmin(page, options = {}) {
  const allow = {
    api: [...(options.allowApi || [])],
    console: [...(options.allowConsole || [])],
    requestFailed: [...(options.allowRequestFailed || [])],
  };
  const apiErrors = [];
  const consoleErrors = [];
  const failedRequests = [];
  const apiResponses = [];

  const matches = (patterns, text) =>
    patterns.some((pattern) =>
      pattern instanceof RegExp ? pattern.test(text) : text.includes(pattern)
    );

  page.on('response', (response) => {
    const url = new URL(response.url());
    if (!url.pathname.startsWith('/api/')) {
      return;
    }
    const entry = `${response.request().method()} ${url.pathname} -> ${response.status()}`;
    apiResponses.push(entry);
    if (response.status() < 400 || matches(allow.api, entry)) {
      return;
    }
    apiErrors.push(`${entry} (${url.pathname}${url.search})`);
  });

  page.on('requestfailed', (request) => {
    const failure = request.failure()?.errorText || '';
    if (failure.includes('ERR_ABORTED')) {
      return;
    }
    const entry = `${request.method()} ${request.url()} (${failure})`;
    if (matches(allow.requestFailed, entry)) {
      return;
    }
    failedRequests.push(entry);
  });

  page.on('console', (message) => {
    if (message.type() !== 'error') {
      return;
    }
    const text = message.text();
    if (matches(allow.console, text)) {
      return;
    }
    consoleErrors.push(`console.error: ${text}`);
  });

  page.on('pageerror', (error) => {
    consoleErrors.push(`pageerror: ${error.message}`);
  });

  return {
    allow,
    apiResponses,
    apiErrors,
    consoleErrors,
    failedRequests,
    reset() {
      apiErrors.length = 0;
      consoleErrors.length = 0;
      failedRequests.length = 0;
    },
    expectClean(label) {
      expect(
        apiErrors,
        `${label}: unexpected API error responses:\n${apiErrors.join('\n')}`
      ).toEqual([]);
      expect(
        failedRequests,
        `${label}: failed network/subresource requests:\n${failedRequests.join('\n')}`
      ).toEqual([]);
      expect(
        consoleErrors,
        `${label}: unexpected browser errors:\n${consoleErrors.join('\n')}`
      ).toEqual([]);
    },
  };
}

/** Routes to the given hash and waits for the dashboard's page wrapper. */
async function openHash(page, hash) {
  await page.evaluate((target) => {
    window.location.hash = target;
  }, hash);
  await expect(page.locator('.page-content').first()).toBeVisible({
    timeout: 15_000,
  });
}

/** Expands the "System" collection group in the sidebar if it is collapsed. */
async function openSystemCollectionsGroup(page) {
  const group = page.locator('.collections-list details.nav-group-system-collections');
  await expect(group).toHaveCount(1);
  if (!(await group.evaluate((element) => element.open))) {
    await group.locator('summary').click();
  }
  await expect(group.locator('button[title="_superusers"]')).toBeVisible();
}

/** Opens the collection settings modal from a collection's records page. */
async function openCollectionSettings(page) {
  await page.locator('.btn-collection-settings').click();
  const modal = page.locator('.modal.collection-upsert-modal');
  await expect(modal).toBeVisible();
  return modal;
}

module.exports = {
  watchAdmin,
  openHash,
  openSystemCollectionsGroup,
  openCollectionSettings,
};