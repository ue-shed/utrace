import { expect as baseExpect, test, type APIRequestContext, type Page } from "@playwright/test";
import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";

/**
 * The run view over a `.utidx` index, read by HTTP range requests from the
 * test-only range server (scripts/range-server.mjs, started by the Playwright
 * config) and as a local file. The index is generated from a synthetic
 * 120-frame run by `web_index_fixture_matches_the_builder` in
 * src/utrace_index/tests.rs: a steady regime, a slow regime (frames 40 to 69)
 * and one 140 ms outlier frame, on GameThread and one worker.
 */
const expect = baseExpect.configure({ timeout: 20_000 });
test.use({ actionTimeout: 15_000 });

const RANGE_SERVER = "http://127.0.0.1:4175";
const INDEX_PATH = "/fixtures/index/synthetic-run.utidx";
const INDEX_URL = `${RANGE_SERVER}${INDEX_PATH}`;
const indexFile = fileURLToPath(new URL("./fixtures/index/synthetic-run.utidx", import.meta.url));
const INDEX_BYTES = statSync(indexFile).size;

type Logged = { path: string; range: string | null; status: number; bytes: number };

async function resetLog(request: APIRequestContext) {
  await request.post(`${RANGE_SERVER}/__reset`);
}

async function indexReads(request: APIRequestContext) {
  const { requests } = (await (await request.get(`${RANGE_SERVER}/__log`)).json()) as { requests: Logged[] };
  const reads = requests.filter((entry) => entry.path === INDEX_PATH);
  return {
    reads,
    count: reads.length,
    bytes: reads.reduce((sum, entry) => sum + entry.bytes, 0),
    whole: reads.filter((entry) => entry.status !== 206).length,
  };
}

function watchErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  return errors;
}

async function expectOverview(page: Page) {
  await expect(page.locator("[data-run-overview-ready]")).toBeVisible();
  const overview = page.locator("[data-run-overview]");
  await expect(overview.locator(".run-summary")).toContainText("120 Game frames");
  await expect(overview.locator(".digest-frame-area")).toHaveAttribute("d", /M/);
  await expect(overview.locator("[data-run-findings] [data-finding]").first()).toBeVisible();
  // The slow regime and the outlier are what the digest should report.
  await expect(overview.locator("[data-finding-kind='outlier_frames']")).toHaveCount(1);
}

/** Click the chart at a fraction of its plot width. */
async function clickChart(page: Page, fraction: number) {
  const chart = page.locator(".digest-chart-svg");
  const box = (await chart.boundingBox())!;
  const left = 52;
  const right = 14;
  await page.mouse.click(box.x + left + (box.width - left - right) * fraction, box.y + box.height / 2);
}

async function expectFrameInWorkspace(page: Page) {
  const workspace = page.locator("[data-index-workspace]");
  await expect(workspace).toBeVisible();
  await expect(workspace.locator("[data-workspace-focus]")).toContainText("Game frame");
  const tracks = workspace.locator("[data-utrace-timeline-ready]");
  await expect(tracks).toBeVisible();
  await expect(tracks).toContainText("GameThread");
  await expect(tracks).toContainText("Foreground Worker #0");
  const timers = workspace.locator("[data-timer-statistics]");
  await expect(timers.getByRole("heading", { name: "Timers in selected range" })).toBeVisible();
  await expect(timers.locator("tbody tr").filter({ hasText: "Child" }).first()).toBeVisible();
  await expect(timers.locator("tbody tr").filter({ hasText: "Outer" }).first()).toBeVisible();
  return workspace;
}

test("opens an index by URL, reading only the ranges it needs", async ({ page, request }) => {
  const errors = watchErrors(page);
  await resetLog(request);
  await page.goto(`/utrace/run?index=${encodeURIComponent(INDEX_URL)}`);
  await expectOverview(page);
  const opened = await indexReads(request);
  // Tail (trailer and manifest), then frames, digest and bookmarks together.
  expect(opened.whole).toBe(0);
  expect(opened.count).toBeLessThanOrEqual(4);
  expect(opened.bytes).toBeLessThan(INDEX_BYTES * 0.35);
  await expect(page.locator("[data-index-status='ready']")).toContainText("overview read");

  // A frame in the steady regime opens at full detail.
  await clickChart(page, 0.15);
  const workspace = await expectFrameInWorkspace(page);
  const frame = await indexReads(request);
  expect(frame.whole).toBe(0);
  expect(frame.count - opened.count).toBeLessThanOrEqual(6);
  expect(frame.bytes).toBeLessThan(INDEX_BYTES * 0.6);
  await expect(workspace.locator("[data-index-io]")).toContainText("requests");

  // Inspect a scope: instances with call stacks, callers and callees.
  await workspace.locator("[data-timer-statistics] tbody tr").filter({ hasText: "Child" }).first().locator("button").click();
  await workspace.getByRole("button", { name: "Scope", exact: true }).click();
  const inspector = workspace.locator("[data-scope-inspector]");
  await expect(inspector.locator("[data-scope-title]")).toHaveText("Child");
  await expect(inspector.locator("[data-scope-instance]").first()).toBeVisible();
  await expect(inspector.locator("[data-scope-instance]").first()).toContainText("Outer");
  await expect(inspector.locator("[data-scope-edges='Called from']")).toContainText("Outer");
  await inspector.getByRole("button", { name: "Whole capture" }).click();
  await expect(inspector.locator("[data-scope-instance-count]")).toHaveText("48,000");
  // Jump from an instance to the timeline.
  await inspector.locator("[data-scope-instance]").first().click();
  await expect(workspace.locator("[data-workspace-focus]")).toContainText("Instance of Child");
  await expect(workspace.locator("[data-utrace-timeline-ready]")).toContainText("Child");

  const total = await indexReads(request);
  expect(total.whole).toBe(0);
  expect(total.bytes).toBeLessThan(INDEX_BYTES);
  expect(errors).toEqual([]);
});

test("a finding opens its window with the scope selected", async ({ page }) => {
  const errors = watchErrors(page);
  await page.goto(`/utrace/run?index=${encodeURIComponent(INDEX_URL)}`);
  await expectOverview(page);
  const finding = page.locator("[data-finding-kind='outlier_frames']");
  await expect(finding).toContainText("Outlier frames");
  await expect(finding.locator(".finding-statement")).toContainText("R");
  // Each worst frame is its own place to look.
  await finding.getByRole("button", { name: /^Frame \d+ · 140/ }).click();
  const workspace = page.locator("[data-index-workspace]");
  await expect(workspace.locator("[data-workspace-focus]")).toContainText("Outlier frame");
  await expect(workspace.locator("[data-utrace-timeline-ready]")).toContainText("Long");
  await page.getByRole("button", { name: "← Run overview" }).click();
  await expect(page.locator("[data-run-overview]")).toBeVisible();
  expect(errors).toEqual([]);
});

test("opens a local .utidx file", async ({ page }) => {
  const errors = watchErrors(page);
  await page.goto("/utrace/run");
  await page.locator("[data-bundle-files]").setInputFiles(indexFile);
  await expectOverview(page);
  await clickChart(page, 0.45);
  const workspace = await expectFrameInWorkspace(page);
  await expect(workspace.locator("[data-index-io]")).toContainText("requests");
  // The capture-wide panels come from the embedded dashboard, on request.
  await workspace.locator("[data-load-dashboard]").click();
  await expect(workspace.getByRole("button", { name: /^Frames/ })).toBeVisible();
  expect(errors).toEqual([]);
});

test("a server that ignores Range fails clearly instead of downloading the index", async ({ page }) => {
  await page.goto(`/utrace/run?index=${encodeURIComponent(`${INDEX_URL}?norange`)}`);
  const problem = page.locator("[data-run-error]");
  await expect(problem).toContainText("does not support range requests");
  await expect(problem).toContainText("ignored the HTTP Range header");
});

test("a missing index names the URL", async ({ page }) => {
  await page.goto(`/utrace/run?index=${encodeURIComponent(`${RANGE_SERVER}/fixtures/index/missing.utidx`)}`);
  await expect(page.locator("[data-run-error]")).toContainText("No index at");
});

test("a bundle that names an index drills in through the index, not the slice", async ({ page, request }) => {
  const errors = watchErrors(page);
  await resetLog(request);
  await page.goto(`/utrace/run?bundle=${encodeURIComponent(`${RANGE_SERVER}/fixtures/index/bundle/bundle.json`)}`);
  await expect(page.locator("[data-run-overview-ready]")).toBeVisible();
  await expect(page.locator("[data-index-status='ready']")).toContainText("overview read");
  await expect(page.locator(".run-summary")).toContainText("120 Game frames");
  await clickChart(page, 0.15);
  await expectFrameInWorkspace(page);
  const { requests } = (await (await request.get(`${RANGE_SERVER}/__log`)).json()) as { requests: Logged[] };
  expect(requests.some((entry) => entry.path.endsWith("/slice.utrace"))).toBe(false);
  expect(requests.filter((entry) => entry.path === INDEX_PATH).every((entry) => entry.status === 206)).toBe(true);
  expect(errors).toEqual([]);
});
