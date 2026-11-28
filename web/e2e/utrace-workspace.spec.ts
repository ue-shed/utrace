import { expect as baseExpect, test } from "@playwright/test";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

const expect = baseExpect.configure({ timeout: 15_000 });
test.use({ actionTimeout: 15_000 });
const workTrace = Buffer.from(
  readFileSync(
    new URL(
      "../../tests/fixtures/tiny/normal-prologue-work.utrace.hex",
      import.meta.url,
    ),
    "utf8",
  )
    .replace(/#.*$/gm, "")
    .replace(/\s/g, ""),
  "hex",
);
const capture = {
  name: "workspace.utrace",
  mimeType: "application/octet-stream",
  buffer: workTrace,
};

test("profiles a selected range with real WASM, links timers to spans, and preserves navigation", async ({
  page,
}, testInfo) => {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto("/utrace");
  await page.locator('input[type="file"]').setInputFiles(capture);
  await expect(page.locator("[data-utrace-dashboard-ready]")).toBeVisible();
  await expect(page.locator("[data-utrace-timeline-ready]")).toBeVisible();
  await page
    .locator("[data-analysis-range]")
    .getByRole("button", { name: "Clear range" })
    .click();
  const timers = page.locator("[data-timer-statistics]");
  await expect(
    timers.getByRole("heading", { name: "Capture-wide timers" }),
  ).toBeVisible();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "3",
    "300",
    "100",
    "3",
  ]);

  await page.getByRole("button", { name: /Worst marker/ }).click();
  await expect(
    page.getByRole("heading", { name: "CPU tracks", exact: true }),
  ).toBeVisible();
  await expect(
    timers.getByRole("heading", { name: "Timers in selected range" }),
  ).toBeVisible();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "1",
    "100",
    "100",
    "1",
    "100",
  ]);
  await page.getByRole("button", { name: "Next frame", exact: true }).click();
  await expect(page.locator("[data-analysis-range]")).toContainText(
    "Marker #1",
  );

  await page.locator(".workspace-exact-range summary").click();
  await page.getByLabel("Start cycle", { exact: true }).fill("50100");
  await page.getByLabel("End cycle", { exact: true }).fill("250100");
  await page.getByRole("button", { name: "Query range", exact: true }).click();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "3",
    "200",
    "66.667",
    "2",
    "200",
  ]);
  await expect(page.locator(".timer-bar")).toHaveCount(3);
  await timers.getByRole("button", { name: "Work", exact: true }).click();
  const inspector = page.locator("[data-timeline-inspector]");
  await expect(inspector).toBeVisible();
  await expect(
    inspector.getByText("Call context", { exact: true }),
  ).toBeVisible();
  await inspector.getByRole("button", { name: /Next/ }).click();
  await expect(inspector).toContainText("occurrence 2 of 3");
  await inspector.getByRole("button", { name: /Previous/ }).click();
  await page.getByRole("button", { name: "Fit window", exact: true }).click();
  const bar = page.locator('.timer-bar[aria-pressed="true"]');
  const widthBefore = Number(await bar.getAttribute("width"));
  await inspector.getByRole("button", { name: "Focus span" }).click();
  await expect
    .poll(async () => Number(await bar.getAttribute("width")))
    .toBeGreaterThan(widthBefore);
  await page.getByRole("button", { name: "Fit window", exact: true }).click();
  await expect
    .poll(async () => Number(await bar.getAttribute("width")))
    .toBeCloseTo(widthBefore, 1);

  const splitter = page.getByRole("separator", { name: "Resize timing view" });
  await splitter.focus();
  await page.keyboard.press("ArrowDown");
  await expect(splitter).toHaveAttribute("aria-valuenow", "352");
  await page.getByRole("button", { name: /^Frames/ }).click();
  await expect(page.locator("[data-utrace-timeline-ready]")).toBeVisible();
  await page.getByRole("button", { name: /^Timers/ }).click();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "3",
    "200",
    "66.667",
    "2",
    "200",
  ]);
  await page.locator(".workspace-exact-range summary").click();
  await page.screenshot({
    path: testInfo.outputPath("timing-workspace.png"),
    fullPage: true,
  });
  await page
    .locator("[data-analysis-range]")
    .getByRole("button", { name: "Clear range" })
    .click();
  await expect(
    timers.getByRole("heading", { name: "Capture-wide timers" }),
  ).toBeVisible();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "3",
    "300",
    "100",
    "3",
  ]);
  await expect(page.locator("[data-utrace-timeline-ready]")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("range controls query marker timestamps and clearing cannot resurrect old results", async ({
  page,
}) => {
  await page.goto("/utrace");
  await page.locator('input[type="file"]').setInputFiles(capture);
  await expect(page.locator("[data-utrace-dashboard-ready]")).toBeVisible();
  const chart = page.locator(".frame-brush-chart");
  await expect(page.locator('input[type="range"]')).toHaveCount(0);
  const bounds = (await chart.boundingBox())!;
  const plotWidth = bounds.width - 66;
  // Select the second and third frames directly on the plot.
  await page.mouse.move(bounds.x + 48 + plotWidth * 0.4, bounds.y + 55);
  await page.mouse.down();
  await page.mouse.move(bounds.x + 48 + plotWidth * 0.9, bounds.y + 55, {
    steps: 5,
  });
  await expect(page.locator("[data-frame-selection]")).toBeVisible();
  await page.mouse.up();
  const timers = page.locator("[data-timer-statistics]");
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "2",
    "200",
    "100",
    "2",
    "200",
  ]);
  await page.getByRole("button", { name: /Worst marker/ }).click();
  await page
    .locator("[data-analysis-range]")
    .getByRole("button", { name: "Clear range" })
    .click();
  await expect(
    timers.getByRole("heading", { name: "Capture-wide timers" }),
  ).toBeVisible();
  await expect(page.locator("[data-utrace-timeline-ready]")).toHaveCount(0);
  await page.getByRole("button", { name: /^Counters/ }).click();
  await page.getByRole("button", { name: /^Timers/ }).click();
  await expect(page.locator("[data-utrace-timeline-ready]")).toHaveCount(0);
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "3",
    "300",
    "100",
    "3",
  ]);
});

test("recovers from a rejected file and fits a narrow screen", async ({
  page,
}, testInfo) => {
  await page.setViewportSize({ width: 600, height: 900 });
  await page.goto("/utrace");
  await expect(
    page.getByRole("heading", { name: "See where the time goes." }),
  ).toBeVisible();
  await page.screenshot({
    path: testInfo.outputPath("workspace-welcome.png"),
    fullPage: true,
  });
  await page.locator('input[type="file"]').setInputFiles({
    name: "broken.utrace",
    mimeType: "application/octet-stream",
    buffer: Buffer.from([1, 2, 3]),
  });
  await expect(page.getByRole("alert")).toBeVisible();
  await expect(page.locator('input[type="file"]')).toBeEnabled();
  await page.locator('input[type="file"]').setInputFiles(capture);
  await expect(page.locator("[data-utrace-dashboard-ready]")).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth + 1,
    ),
  ).toBe(true);
});

const realCapture = process.env.UTRACE_WORKSPACE_TRACE;
test("streams usable tracks and accepts chart selection before the real capture finishes", async ({
  page,
}, testInfo) => {
  test.skip(
    !realCapture || !existsSync(realCapture),
    "set UTRACE_WORKSPACE_TRACE to a real capture",
  );
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto("/utrace");
  const started = Date.now();
  await page.locator('input[type="file"]').setInputFiles(resolve(realCapture!));
  await expect(page.locator(".timer-bar").first()).toBeVisible({
    timeout: 120_000,
  });
  const firstTracksMs = Date.now() - started;
  await expect(page.locator("[data-live-analysis]")).toBeVisible();
  await expect(page.locator("[data-utrace-dashboard-ready]")).toHaveCount(0);
  const chart = page.locator(".frame-brush-chart");
  await chart.focus();
  await page.keyboard.press("End");
  await expect(page.locator("[data-analysis-range]")).toBeVisible();
  await expect(page.locator("[data-live-analysis]")).toBeVisible();
  await page.screenshot({ path: testInfo.outputPath("live-workspace.png") });
  await expect(page.locator("[data-utrace-dashboard-ready]")).toBeVisible({
    timeout: 120_000,
  });
  const completeMs = Date.now() - started;
  // A broad selection used to fail at 100,000 metadata identities.
  await chart.focus();
  await page.keyboard.press("Home");
  await page.keyboard.press("Shift+End");
  const timers = page.locator("[data-timer-statistics]");
  await expect(timers).toHaveAttribute("aria-busy", "false", {
    timeout: 60_000,
  });
  await expect(timers.locator("tbody tr").first()).toBeVisible();
  await expect(
    timers.getByRole("columnheader", { name: /Inclusive \(ms\)/i }),
  ).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: /Worst marker/ }),
  ).not.toContainText("0.00 ms");
  await expect(page.locator("[data-utrace-timeline-ready]")).toBeVisible({ timeout: 60_000 });
  await expect(page.locator(".timer-bar").first()).toBeVisible();
  await page.screenshot({
    path: testInfo.outputPath("completed-workspace.png"),
  });
  expect(errors).toEqual([]);
  await testInfo.attach("load-milestones", {
    body: JSON.stringify({ firstTracksMs, completeMs }),
    contentType: "application/json",
  });
  console.log(JSON.stringify({ firstTracksMs, completeMs }));
});
