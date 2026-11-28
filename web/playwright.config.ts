import { defineConfig } from "@playwright/test";

const benchmarkPort = 4174;
const benchmarkBaseUrl = `http://127.0.0.1:${benchmarkPort}`;
const rangePort = 4175;
/** Where e2e tests reach the range server (see scripts/range-server.mjs). */
const rangeBaseUrl = `http://127.0.0.1:${rangePort}`;

export default defineConfig({
  testDir: "./e2e",
  outputDir: "./test-results",
  fullyParallel: false,
  workers: 1,
  timeout: 180_000,
  expect: { timeout: 120_000 },
  reporter: [["line"]],
  use: {
    baseURL: benchmarkBaseUrl,
    headless: true,
    viewport: { width: 1600, height: 1000 },
    trace: "retain-on-failure",
  },
  webServer: [
    {
      command: `npx vite preview --host 127.0.0.1 --port ${benchmarkPort} --strictPort`,
      url: `${benchmarkBaseUrl}/utrace`,
      reuseExistingServer: false,
      timeout: 120_000,
    },
    {
      // Test-only static server that honours Range, for index reads from the
      // Worker. Set UTRACE_RANGE_LOCAL_ROOT to also serve local captures at /local/.
      command: `node scripts/range-server.mjs --port ${rangePort} --mount /fixtures=e2e/fixtures`,
      url: `${rangeBaseUrl}/__log`,
      reuseExistingServer: false,
      timeout: 30_000,
    },
  ],
});
