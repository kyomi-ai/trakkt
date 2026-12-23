import { defineConfig, devices } from '@playwright/test';

// The login page's own tests. No shared setup or stored session: they start
// signed out, on an empty database (see the spec's header).
export default defineConfig({
  testDir: './login',
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  workers: 1,
  reporter: [['list']],
  timeout: 30_000,
  expect: { timeout: 10_000 },
  use: {
    baseURL: process.env.BASE_URL ?? 'http://localhost:8099',
    screenshot: 'only-on-failure',
    actionTimeout: 10_000,
    navigationTimeout: 15_000,
  },
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        // One case is Back restoring the page as it was left. The headless shell
        // has no back/forward cache and Playwright turns it off elsewhere, so
        // this needs the full browser with the cache left on.
        channel: 'chromium',
        launchOptions: { ignoreDefaultArgs: ['--disable-back-forward-cache'] },
      },
    },
  ],
});
