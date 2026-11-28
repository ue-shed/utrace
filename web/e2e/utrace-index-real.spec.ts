import { expect, test, type APIRequestContext, type Page } from "@playwright/test";
import { existsSync, statSync } from "node:fs";
import { join } from "node:path";

/**
 * Opens a real capture index over HTTP range requests from the test-only
 * range server, and measures time, requests and bytes to a usable overview,
 * to the longest frame's tracks and timers, and to the instances of a scope.
 *
 * Opt in with UTRACE_RANGE_LOCAL_ROOT=<directory> (served at /local/ by the
 * range server) and UTRACE_INDEX_REAL=<.utidx file name in it>. Optional:
 * UTRACE_INDEX_REAL_SCOPE (default Multicast_BroadcastEnemyKilledEvent) and
 * UTRACE_INDEX_SCREENSHOTS=<directory> for screenshots outside the repo.
 */
const root = process.env.UTRACE_RANGE_LOCAL_ROOT;
const name = process.env.UTRACE_INDEX_REAL;
const scope = process.env.UTRACE_INDEX_REAL_SCOPE ?? "Multicast_BroadcastEnemyKilledEvent";
const shots = process.env.UTRACE_INDEX_SCREENSHOTS;
const RANGE_SERVER = "http://127.0.0.1:4175";

test.skip(
  !root || !name || !existsSync(join(root, name)),
  "set UTRACE_RANGE_LOCAL_ROOT and UTRACE_INDEX_REAL to a .utidx in it",
);

type Logged = { path: string; status: number; bytes: number };

async function reads(request: APIRequestContext) {
  const { requests } = (await (await request.get(`${RANGE_SERVER}/__log`)).json()) as { requests: Logged[] };
  const index = requests.filter((entry) => entry.path === `/local/${name}`);
  return {
    requests: index.length,
    bytes: index.reduce((sum, entry) => sum + entry.bytes, 0),
    whole: index.filter((entry) => entry.status !== 206).length,
  };
}

async function phase<T>(request: APIRequestContext, run: () => Promise<T>) {
  await request.post(`${RANGE_SERVER}/__reset`);
  const started = Date.now();
  await run();
  const ms = Date.now() - started;
  // Let reads that finish after the UI settles land in the log.
  return { ms, ...(await reads(request)) };
}

async function shot(page: Page, file: string, fullPage = false) {
  if (shots) await page.screenshot({ path: join(shots, file), fullPage });
}

test("real index: overview, longest frame and scope instances by range requests", async ({ page, request }, testInfo) => {
  test.setTimeout(600_000);
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const url = `${RANGE_SERVER}/local/${encodeURIComponent(name!)}`;

  const overview = await phase(request, async () => {
    await page.goto(`/utrace/run?index=${encodeURIComponent(url)}`);
    await expect(page.locator("[data-run-overview-ready]")).toBeVisible({ timeout: 120_000 });
    await expect(page.locator(".digest-frame-area")).toHaveAttribute("d", /M/);
  });
  const findings = await page.locator("[data-finding]").count();
  await shot(page, "index-overview.png");
  await shot(page, "index-overview-full.png", true);

  const worst = await phase(request, async () => {
    await page.locator("[data-open-worst-frame]").click();
    const workspace = page.locator("[data-index-workspace]");
    await expect(workspace.locator(".timer-bar").first()).toBeVisible({ timeout: 120_000 });
  });
  const workspace = page.locator("[data-index-workspace]");
  const timers = await phase(request, async () => {
    await expect(workspace.locator("[data-timer-statistics] tbody tr[data-virtualized-row]").first()).toBeVisible({
      timeout: 120_000,
    });
  });
  const tracksText = await workspace.locator("[data-utrace-timeline-ready] .timer-readout").textContent();
  await shot(page, "index-worst-frame.png");

  const instances = await phase(request, async () => {
    await workspace.getByRole("button", { name: "Scope", exact: true }).click();
    const inspector = workspace.locator("[data-scope-inspector]");
    await inspector.getByLabel("Scope name").fill(scope);
    await inspector.getByRole("button", { name: "Inspect", exact: true }).click();
    await inspector.getByRole("button", { name: "Whole capture" }).click();
    await expect(inspector.locator("[data-scope-instance]").first()).toBeVisible({ timeout: 120_000 });
  });
  const instanceCount = await workspace.locator("[data-scope-instance-count]").textContent();
  await workspace.locator("[data-scope-inspector]").scrollIntoViewIfNeeded();
  await shot(page, "index-scope-instances.png", true);

  const jump = await phase(request, async () => {
    await workspace.locator("[data-scope-instance]").first().click();
    await expect(workspace.locator("[data-workspace-focus]")).toContainText("Instance of");
    await expect(workspace.locator(".timer-bar").first()).toBeVisible({ timeout: 120_000 });
  });
  await shot(page, "index-scope-instance-timeline.png");

  // A finding's look target opens its window with the scope selected.
  await workspace.getByRole("button", { name: "← Run overview" }).click();
  const look = await phase(request, async () => {
    await page.locator("[data-finding]").first().locator("[data-finding-look]").click();
    await expect(workspace.locator(".timer-bar").first()).toBeVisible({ timeout: 120_000 });
  });
  await shot(page, "index-first-finding.png");

  const report = {
    index: name,
    indexBytes: statSync(join(root!, name!)).size,
    findings,
    overview,
    worstFrameTracks: worst,
    worstFrameTimers: timers,
    tracksText,
    scope,
    instanceCount,
    scopeInstances: instances,
    jumpToInstance: jump,
    firstFindingLook: look,
  };
  console.log(`real index: ${JSON.stringify(report)}`);
  await testInfo.attach("real-index.json", { body: JSON.stringify(report, null, 2), contentType: "application/json" });
  for (const step of [overview, worst, timers, instances, jump, look]) expect(step.whole).toBe(0);
  expect(errors).toEqual([]);
});
