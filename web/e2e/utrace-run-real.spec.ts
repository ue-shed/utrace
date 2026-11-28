import { expect, test } from "@playwright/test";
import { existsSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

/**
 * Opens a real run bundle written by `uasset utrace bundle`. Opt in with
 * UTRACE_RUN_BUNDLE_DIR=<bundle directory>; set UTRACE_RUN_EXPECT_WORST_TIMER
 * to the scope that should lead the worst-frame window by self time on the
 * game thread. Without the directory this test is skipped.
 */
const bundleDir = process.env.UTRACE_RUN_BUNDLE_DIR;
const expectedLeader = process.env.UTRACE_RUN_EXPECT_WORST_TIMER;

test.skip(!bundleDir || !existsSync(join(bundleDir, "bundle.json")), "set UTRACE_RUN_BUNDLE_DIR to a bundle directory");

test("real bundle: overview, slice and worst-frame window", async ({ page }, testInfo) => {
  test.setTimeout(600_000);
  const dir = bundleDir!;
  await page.route((url) => url.pathname.startsWith("/real-bundle/"), async (route) => {
    const name = new URL(route.request().url()).pathname.split("/").pop()!;
    const path = join(dir, name);
    if (!existsSync(path)) return route.fulfill({ status: 404, body: "not found" });
    return route.fulfill({
      status: 200,
      body: readFileSync(path),
      headers: { "content-type": "application/octet-stream" },
    });
  });
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));

  const started = Date.now();
  await page.goto("/utrace/run?bundle=/real-bundle/bundle.json");
  await expect(page.locator("[data-run-overview-ready]")).toBeVisible({ timeout: 120_000 });
  const overviewMs = Date.now() - started;
  await expect(page.locator("[data-slice-status='ready']")).toBeVisible({ timeout: 300_000 });
  const sliceDownloadedMs = Date.now() - started;
  await page.screenshot({ path: testInfo.outputPath("real-overview.png"), fullPage: true });
  await page.getByRole("button", { name: "Call trees", exact: true }).click();
  await page.screenshot({ path: testInfo.outputPath("real-overview-call-tree.png"), fullPage: true });
  await page.getByRole("button", { name: "Timers", exact: true }).click();

  const worstCard = page.locator("[data-window-card]", { hasText: "Worst frame in range" });
  const worstIndex = Number(await worstCard.getAttribute("data-window-card"));
  const drillStarted = Date.now();
  await worstCard.getByRole("button", { name: /^Open W\d+ in workspace$/ }).click();
  const workspace = page.locator("[data-run-workspace]");
  await expect(workspace.locator(".timer-bar").first()).toBeVisible({ timeout: 300_000 });
  const firstTracksMs = Date.now() - drillStarted;
  await expect(workspace.locator("[data-utrace-dashboard-ready]")).toBeVisible({ timeout: 300_000 });
  const sliceReadyMs = Date.now() - drillStarted;
  await expect(workspace.locator(`[data-slice-window='${worstIndex}']`)).toHaveAttribute("aria-pressed", "true");

  const threadSelect = workspace.locator(".workspace-timing select").first();
  const gameThread = await threadSelect
    .locator("option")
    .evaluateAll((options) =>
      (options as HTMLOptionElement[]).find((option) => option.textContent?.startsWith("GameThread"))?.value,
    );
  expect(gameThread).toBeTruthy();
  await threadSelect.selectOption(gameThread!);
  const timers = workspace.locator("[data-timer-statistics]");
  await expect(timers.getByRole("heading", { name: "Timers in selected range" })).toBeVisible();
  const selfHeader = timers.locator("th", { hasText: "Self (ms)" });
  await selfHeader.click();
  if ((await selfHeader.textContent())?.includes("↑")) await selfHeader.click();
  await expect(selfHeader).toContainText("↓");
  const leader = (await timers.locator("tbody tr[data-virtualized-row]").first().locator("td").first().textContent())?.trim();
  await page.screenshot({ path: testInfo.outputPath("real-workspace-worst.png"), fullPage: true });
  await workspace.getByRole("button", { name: "← Run overview" }).click();
  await page.setViewportSize({ width: 390, height: 860 });
  await expect(page.locator("[data-run-overview]")).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
  await page.screenshot({ path: testInfo.outputPath("real-overview-narrow.png"), fullPage: true });

  const sizes = Object.fromEntries(
    ["bundle.json", "digest.json", "slice.utrace"].map((name) => [name, statSync(join(dir, name)).size]),
  );
  const report = { overviewMs, sliceDownloadedMs, firstTracksMs, sliceReadyMs, worstIndex, leader, sizes };
  console.log(`real bundle: ${JSON.stringify(report)}`);
  await testInfo.attach("real-bundle.json", { body: JSON.stringify(report, null, 2), contentType: "application/json" });
  if (expectedLeader) expect(leader).toBe(expectedLeader);
  expect(errors).toEqual([]);
});
