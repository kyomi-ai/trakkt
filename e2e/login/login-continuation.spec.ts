// SPDX-License-Identifier: AGPL-3.0-or-later

// How the login page hands a signed-in user on, and how the approval page it
// hands them to answers the app.
//
// Run with playwright.login.config.ts against a freshly created database of a
// self-hosted server without SMTP: there, signing up creates the account in one
// step, and only the first account can be created that way.

import { test, expect, APIRequestContext, BrowserContext, Page } from '@playwright/test';

const PASSWORD = 'local-test-password-1';
const CONTINUE = '/api/v1/oauth/authorize/continue';
// Long enough for a second navigation to have been requested.
const SETTLE_MS = 3000;

const EMAIL = 'approver@example.test';

// The first test creates the account the others sign in with.
test.describe.configure({ mode: 'serial' });

/** Start an MCP sign-in while signed out and return its pending id. */
async function pendingSignIn(baseURL: string, request: APIRequestContext): Promise<string> {
  const callback = `${baseURL}/api/health`;
  const registration = await request.post('/api/v1/oauth/register', {
    data: { redirect_uris: [callback], client_name: 'Login continuation test' },
  });
  const { client_id } = await registration.json();
  const query = new URLSearchParams({ client_id, redirect_uri: callback, state: 's' });
  const response = await request.get(`/api/v1/oauth/authorize?${query}`, { maxRedirects: 0 });
  return new URL(response.headers()['location']).searchParams.get('oauth_continue')!;
}

function countContinuations(context: BrowserContext): string[] {
  const seen: string[] = [];
  context.on('request', (r) => {
    if (r.url().includes(CONTINUE)) seen.push(r.url());
  });
  return seen;
}

/** Fill in and submit the signup form. */
async function createAccount(page: Page, email: string) {
  await page.locator('#signup-email').fill(email);
  await page.locator('#signup-name').fill('Approver');
  await page.locator('#signup-password').fill(PASSWORD);
  await page.locator('form button[type="submit"]').click();
}

async function signIn(page: Page, email: string) {
  await page.locator('#login-email').fill(email);
  await page.locator('#login-password').fill(PASSWORD);
  await page.locator('form button[type="submit"]').click();
}

test.describe('Login page continuation', () => {
  test('creating an account continues the sign-in, once', async ({ page, context, request, baseURL }) => {
    const seen = countContinuations(context);
    await page.goto(`/signup?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
    await createAccount(page, EMAIL);
    await expect.poll(() => seen.length).toBeGreaterThan(0);
    await page.waitForTimeout(SETTLE_MS);
    expect(seen).toHaveLength(1);
  });

  test('password sign-in asks for the continuation once', async ({ page, context, request, baseURL }) => {
    const seen = countContinuations(context);
    await page.goto(`/login?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
    await signIn(page, EMAIL);
    await expect.poll(() => seen.length).toBeGreaterThan(0);
    await page.waitForTimeout(SETTLE_MS);
    expect(seen).toHaveLength(1);
  });

  test('arriving signed in asks for the continuation once', async ({ page, context, request, baseURL }) => {
    await page.goto('/login');
    await signIn(page, EMAIL);
    await page.waitForURL((url) => url.pathname !== '/login');

    const seen = countContinuations(context);
    await page.goto(`/login?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
    await expect.poll(() => seen.length).toBeGreaterThan(0);
    await page.waitForTimeout(SETTLE_MS);
    expect(seen).toHaveLength(1);
  });

  test('a redirect back to the login page goes home', async ({ page }) => {
    await page.goto('/login?redirect=/login');
    await signIn(page, EMAIL);
    await page.waitForURL((url) => url.pathname === '/');
  });

  for (const [button, answer] of [
    ['Allow', 'code'],
    ['Cancel', 'error'],
  ] as const) {
    test(`${button} on the approval page returns to the app`, async ({ page, request, baseURL }) => {
      await page.goto(`/login?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
      await signIn(page, EMAIL);
      await expect(page.getByText('Login continuation test')).toBeVisible();
      await page.getByRole('button', { name: button }).click();
      await page.waitForURL((url) => url.pathname === '/api/health');
      const returned = new URL(page.url()).searchParams;
      expect([...returned.keys()]).toEqual([answer, 'state', 'iss']);
      expect(returned.get('state')).toBe('s');
    });
  }

  test('clicking Allow again while the answer is on its way still returns to the app', async ({
    page,
    request,
    baseURL,
  }) => {
    await page.goto(`/login?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
    await signIn(page, EMAIL);
    const allow = page.getByRole('button', { name: 'Allow' });
    const { x, y, width, height } = (await allow.boundingBox())!;
    // The server has the decision at once; the browser hears back late.
    await page.route('**/api/v1/oauth/authorize', async (route) => {
      const response = await route.fetch();
      await new Promise((resolve) => setTimeout(resolve, 1000));
      await route.fulfill({ response }).catch(() => {});
    });
    // A slow page can finish loading, and report itself shown, only after the
    // first click. The page does this itself: nothing can be run in it from
    // outside while it is navigating.
    await page.evaluate(() =>
      addEventListener('submit', () =>
        setTimeout(() => dispatchEvent(new PageTransitionEvent('pageshow')), 50),
      ),
    );
    await page.mouse.click(x + width / 2, y + height / 2);
    await page.waitForTimeout(200);
    await page.mouse.click(x + width / 2, y + height / 2);
    await page.waitForURL((url) => url.pathname === '/api/health');
    expect(new URL(page.url()).searchParams.get('code')).toBeTruthy();
  });

  test('the page restored by Back can be left again', async ({ page, context, request, baseURL }) => {
    const seen = countContinuations(context);
    await page.goto(`/login?oauth_continue=${await pendingSignIn(baseURL!, request)}`);
    await page.evaluate(() => Object.assign(window, { leftOnce: true }));
    await signIn(page, EMAIL);
    await page.waitForURL((url) => !url.pathname.startsWith('/login'));
    expect(seen).toHaveLength(1);

    await context.clearCookies();
    await page.goBack({ waitUntil: 'commit' });
    // The same document, not a reload of it.
    await page.waitForURL((url) => url.pathname === '/login', { waitUntil: 'commit' });
    await page.waitForTimeout(SETTLE_MS);
    expect(await page.evaluate(() => 'leftOnce' in window)).toBe(true);
    await signIn(page, EMAIL);
    await expect.poll(() => seen.length).toBe(2);
  });
});
