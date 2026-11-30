// Logs page filtering coverage.
//
// The dashboard builds `GET /api/logs?filter=(data.auth!='_superusers')&&
// (message~"...")&&(created <= "...")`: every clause is wrapped in
// parentheses before it is joined. Ferrobase's `/api/logs` parser
// (crates/ferrobase-api/src/logs_api.rs, apply_filter) only recognizes bare
// clauses, so it ignores the whole filter and returns every row. This test
// asserts the intended filtered result and reports that gap; it does not
// weaken the assertion to a page-load smoke check.
const { test, expect } = require('@playwright/test');

const {
  UI_PATH,
  uniqueName,
  watchBrowserErrors,
  login,
  superuserHeaders,
} = require('./support/admin');

test.describe('Ferrobase admin logs', () => {
  test('filters request logs by message through the UI', async ({ page }) => {
    const monitor = watchBrowserErrors(page);

    await login(page);

    // Use a unique 404 path so this entry cannot be produced by another test
    // or by the dashboard's own requests.
    const marker = uniqueName('pw2_log_probe');
    const probeResponse = await page.request.get(`/${marker}`);
    expect(probeResponse.status(), `GET /${marker} should be logged as a 404`).toBe(404);

    // Request logging is asynchronous (queued writes to auxiliary.db); poll the
    // same API the dashboard uses until this exact request is persisted.
    await expect
      .poll(
        async () => {
          const headers = await superuserHeaders(page);
          const response = await page.request.get('/api/logs?page=1&perPage=200', {
            headers,
          });
          if (!response.ok()) {
            return false;
          }
          const body = await response.json();
          const items = Array.isArray(body.items) ? body.items : [];
          return items.some((item) => String(item?.message || '').includes(marker));
        },
        {
          message: `the request logger should persist GET /${marker}`,
          timeout: 15_000,
        }
      )
      .toBe(true);

    await page.goto(`${UI_PATH}#/logs`);
    const logsPage = page.locator('.page-logs');
    await expect(logsPage).toBeVisible({ timeout: 15_000 });
    await expect(page.locator('.logs-table')).toBeVisible({ timeout: 15_000 });
    await monitor.expectClean('logs page');

    // The logs search bar is a contenteditable code editor (not an <input>).
    const search = page.locator('.logs-searchbar [role="textbox"]');
    await expect(search).toBeVisible();
    await search.click();
    await search.fill(`message~"${marker}"`);

    const filterResponsePromise = page.waitForResponse((response) => {
      if (new URL(response.url()).pathname !== '/api/logs') {
        return false;
      }
      const filter = new URL(response.url()).searchParams.get('filter') || '';
      return filter.includes(marker);
    });

    await search.press('Enter');
    const filterResponse = await filterResponsePromise;
    expect(filterResponse.status(), `GET ${filterResponse.url()} should succeed`).toBe(200);

    const body = await filterResponse.json();
    const items = Array.isArray(body.items) ? body.items : [];
    expect(
      items.length,
      `GET ${filterResponse.url()} should return only the matching log entry; ` +
        `Ferrobase returned ${items.length} rows, i.e. the dashboard filter was ignored`
    ).toBe(1);
    expect(items[0].message).toContain(marker);

    // The rendered page must only show the matching row too. The dashboard
    // sets the row id through the `rid` DOM property (not an attribute), so
    // select the rendered data rows by their role instead.
    await expect(page.locator('.logs-table tbody tr[role="button"]')).toHaveCount(1);
    await expect(page.locator('.logs-table')).toContainText(marker);

    await monitor.expectClean('logs filter');
  });
});