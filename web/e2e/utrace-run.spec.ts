import { expect as baseExpect, test, type Page, type Route } from "@playwright/test";
import { readFileSync } from "node:fs";
import { gzipSync } from "node:zlib";

/**
 * The run view against the committed tiny bundle, generated from
 * tests/fixtures/tiny/comparison-work.utrace.hex (tests/tiny_corpus.rs keeps
 * it in sync). The tiny trace has three 100 ms Game frames with one Work scope
 * each; the digest keeps one window over frames 1 and 2.
 */
const expect = baseExpect.configure({ timeout: 20_000 });
test.use({ actionTimeout: 15_000 });

const fixture = (name: string) =>
  readFileSync(new URL(`./fixtures/tiny-bundle/${name}`, import.meta.url));
const manifestBytes = fixture("bundle.json");
const digestBytes = fixture("digest.json");
const sliceBytes = Buffer.from(
  fixture("slice.utrace.hex")
    .toString("utf8")
    .replace(/#.*$/gm, "")
    .replace(/\s/g, ""),
  "hex",
);

const BUNDLE_DIR = "/bundles/tiny/";

type Files = Record<string, Buffer | number>;

/** Serve bundle files at `/bundles/tiny/<name>`; numbers are HTTP statuses. */
async function serveBundle(page: Page, files: Files) {
  await page.route((url) => url.pathname.startsWith(BUNDLE_DIR), async (route: Route) => {
    const name = new URL(route.request().url()).pathname.slice(BUNDLE_DIR.length);
    const body = files[name];
    if (body == null) return route.fulfill({ status: 404, body: "not found" });
    if (typeof body === "number") return route.fulfill({ status: body, body: "error" });
    return route.fulfill({
      status: 200,
      body,
      headers: { "content-type": "application/octet-stream" },
    });
  });
}

function watchErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  return errors;
}

async function expectOverview(page: Page) {
  await expect(page.locator("[data-run-overview-ready]")).toBeVisible();
  const overview = page.locator("[data-run-overview]");
  await expect(overview.locator(".run-summary")).toContainText("0.30 s");
  await expect(overview.locator(".run-summary")).toContainText("3 Game frames");
  await expect(overview.locator("[data-window-card='0']")).toContainText("W1");
  await expect(overview.locator("[data-window-card='0']")).toContainText(
    "Worst frame in range: frame 1 took 100.00 ms",
  );
  await expect(overview.locator("[data-chart-window='0']")).toHaveCount(1);
  await expect(overview.locator("[data-regime='0']")).toHaveCount(1);
  const timers = overview.locator("[data-run-timers]");
  await expect(timers.locator("tbody tr[data-virtualized-row] td").first()).toHaveText("Work");
  await expect(timers.locator("[data-evidence]")).toHaveAttribute("data-evidence", "exact");
}

test("opens a bundle by URL, shows the whole run, and drills into a window", async ({
  page,
}, testInfo) => {
  const errors = watchErrors(page);
  // Gzipped digest under its plain name, gzipped slice under a .gz name.
  await serveBundle(page, {
    "bundle.json": manifestBytes,
    "digest.json": gzipSync(digestBytes),
    "slice.utrace.gz": gzipSync(sliceBytes),
  });
  await page.goto(`/utrace/run?bundle=${encodeURIComponent(`${BUNDLE_DIR}bundle.json`)}`);
  await expectOverview(page);
  await expect(page.locator("[data-slice-status='ready']")).toContainText("was gzipped");

  // Totals versus per frame, and a search that filters rows.
  const timers = page.locator("[data-run-timers]");
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "100",
    "100",
    "1",
    "100.0%",
  ]);
  await timers.getByRole("button", { name: "Total", exact: true }).click();
  await expect(timers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "300",
    "300",
    "3",
    "100.0%",
  ]);
  await timers.getByPlaceholder("Find a scope…").fill("nothing");
  await expect(timers).toContainText("No scopes on this thread");

  await page.getByRole("button", { name: "Call trees", exact: true }).click();
  await expect(page.locator("[data-run-call-trees] tbody")).toContainText("Work");
  await page.getByRole("button", { name: "Capture & slice", exact: true }).click();
  await expect(page.locator("[data-run-slice-report]")).toContainText(
    "describe only the kept windows",
  );
  await page.screenshot({ path: testInfo.outputPath("run-overview.png"), fullPage: true });

  await page.getByRole("button", { name: "Open W1 in workspace" }).click();
  const workspace = page.locator("[data-run-workspace]");
  await expect(workspace.locator("[data-utrace-dashboard-ready]")).toBeVisible();
  await expect(page.locator("[data-run-overview]")).toBeHidden();
  const strip = workspace.locator("[data-slice-strip]");
  await expect(strip).toContainText("1 window");
  await expect(strip).toContainText("Time between windows was not kept");
  // The third frame only touches the window end, so it is hidden.
  await expect(strip).toContainText("1 frame touching a window edge is hidden");
  await expect(strip.locator("[data-slice-window='0']")).toHaveAttribute("aria-pressed", "true");
  await expect(workspace.locator(".workspace-navigator")).toContainText(
    "2 markers in 1 kept window",
  );
  await expect(workspace.locator("[data-slice-scope]")).toContainText(
    "cover only the kept window (0.20 s of the 0.30 s range)",
  );
  const workspaceTimers = workspace.locator("[data-timer-statistics]");
  await expect(
    workspaceTimers.getByRole("heading", { name: "Timers in selected range" }),
  ).toBeVisible();
  // The selection is preset to the window: two Work scopes, 200 ms.
  await expect(workspaceTimers.locator("tbody tr[data-virtualized-row] td")).toHaveText([
    "Work",
    "2",
    "200",
    "100",
    "2",
    "200",
  ]);
  await expect(workspace.locator("[data-analysis-range]")).toContainText("200 ms");

  // A range reaching past the window is limited to it.
  await workspace.locator(".workspace-exact-range summary").click();
  await workspace.getByLabel("Start cycle", { exact: true }).fill("150000");
  await workspace.getByLabel("End cycle", { exact: true }).fill("290000");
  await workspace.getByRole("button", { name: "Query range", exact: true }).click();
  await expect(strip).toContainText("Selection limited to W1");
  await expect(workspace.getByLabel("End cycle", { exact: true })).toHaveValue("200100");

  await workspace.getByRole("button", { name: "All windows", exact: true }).first().click();
  await expect(
    workspaceTimers.getByRole("heading", { name: "Timers in all kept windows" }),
  ).toBeVisible();
  await page.screenshot({ path: testInfo.outputPath("run-workspace.png"), fullPage: true });

  // Back to the overview and in again keeps the parsed slice.
  await workspace.getByRole("button", { name: "← Run overview" }).click();
  await expect(page.locator("[data-run-overview]")).toBeVisible();
  await page.locator("[data-chart-window='0']").click();
  await expect(workspace).toBeVisible();
  await expect(workspaceTimers.locator("tbody tr[data-virtualized-row] td").first()).toHaveText(
    "Work",
  );
  await expect(workspace.locator("[data-utrace-dashboard-ready]")).toHaveCount(1);
  expect(errors).toEqual([]);
});

test("opens a bundle from local files", async ({ page }) => {
  const errors = watchErrors(page);
  await page.goto("/utrace/run");
  await expect(page.getByRole("heading", { name: /Read the whole run/ })).toBeVisible();
  await page.locator("[data-bundle-files]").setInputFiles([
    { name: "bundle.json", mimeType: "application/json", buffer: manifestBytes },
    { name: "digest.json.gz", mimeType: "application/gzip", buffer: gzipSync(digestBytes) },
    { name: "slice.utrace", mimeType: "application/octet-stream", buffer: sliceBytes },
  ]);
  await expectOverview(page);
  await expect(page.locator("[data-slice-status='ready']")).toBeVisible();
  await page.getByRole("button", { name: "Open W1 in workspace" }).click();
  const workspace = page.locator("[data-run-workspace]");
  await expect(workspace.locator("[data-utrace-dashboard-ready]")).toBeVisible();
  await expect(
    workspace.locator("[data-timer-statistics] tbody tr[data-virtualized-row] td").first(),
  ).toHaveText("Work");
  expect(new URL(page.url()).searchParams.get("bundle")).toBeNull();
  expect(errors).toEqual([]);
});

test("explains missing, mismatched, unsupported and unreachable bundles", async ({ page }) => {
  const errors = watchErrors(page);

  // Missing slice: the overview still works and the slice problem is named.
  await serveBundle(page, { "bundle.json": manifestBytes, "digest.json": digestBytes });
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expect(page.locator("[data-run-overview-ready]")).toBeVisible();
  await expect(page.locator("[data-slice-error]")).toContainText("Bundle file missing");
  await expect(page.locator("[data-slice-error]")).toContainText("slice.utrace.gz");
  await expect(page.getByRole("button", { name: "Open W1 in workspace" })).toBeDisabled();
  await page.unrouteAll();

  // A slice from another run.
  const tampered = Buffer.from(sliceBytes);
  tampered[tampered.length - 1] ^= 0xff;
  await serveBundle(page, {
    "bundle.json": manifestBytes,
    "digest.json": digestBytes,
    "slice.utrace": tampered,
  });
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expect(page.locator("[data-slice-error]")).toContainText("Bundle files do not match");
  await expect(page.locator("[data-slice-error]")).toContainText("does not belong to this bundle");
  await page.unrouteAll();

  // A schema version this viewer does not know.
  const future = JSON.parse(manifestBytes.toString("utf8"));
  future.schema_version = 99;
  await serveBundle(page, { "bundle.json": Buffer.from(JSON.stringify(future)) });
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expect(page.locator("[data-run-error]")).toContainText("Unsupported bundle version");
  await expect(page.locator("[data-run-error]")).toContainText("version 99 is not supported");
  await page.unrouteAll();

  // A missing digest stops the overview with a clear message.
  await serveBundle(page, { "bundle.json": manifestBytes, "slice.utrace": sliceBytes });
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expect(page.locator("[data-run-error]")).toContainText("Bundle file missing");
  await expect(page.locator("[data-run-error]")).toContainText("digest.json");
  await page.unrouteAll();

  // Server errors.
  await serveBundle(page, { "bundle.json": 503 });
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expect(page.locator("[data-run-error]")).toContainText("HTTP 503");
  await page.unrouteAll();

  // A cross-origin host that refuses the request (as a CORS failure looks to fetch).
  await page.route("https://bundles.invalid/**", (route) => route.abort("failed"));
  await page.goto(
    `/utrace/run?bundle=${encodeURIComponent("https://bundles.invalid/run/bundle.json")}`,
  );
  await expect(page.locator("[data-run-error]")).toContainText("Bundle server unreachable");
  await expect(page.locator("[data-run-error]")).toContainText("CORS");
  await page.unrouteAll();

  // Local files without the manifest.
  await page.goto("/utrace/run");
  await page.locator("[data-bundle-files]").setInputFiles([
    { name: "digest.json", mimeType: "application/json", buffer: digestBytes },
  ]);
  await expect(page.locator("[data-run-error]")).toContainText("No bundle.json among the chosen files");
  // And the picker still works afterwards.
  await page.locator("[data-bundle-files]").setInputFiles([
    { name: "bundle.json", mimeType: "application/json", buffer: manifestBytes },
    { name: "digest.json", mimeType: "application/json", buffer: digestBytes },
    { name: "slice.utrace", mimeType: "application/octet-stream", buffer: sliceBytes },
  ]);
  await expectOverview(page);
  await expect(page.locator("[data-run-error]")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("fits a narrow screen", async ({ page }, testInfo) => {
  await page.setViewportSize({ width: 390, height: 860 });
  await serveBundle(page, {
    "bundle.json": manifestBytes,
    "digest.json": digestBytes,
    "slice.utrace": sliceBytes,
  });
  await page.goto("/utrace/run");
  const noHorizontalScroll = () =>
    page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1);
  expect(await noHorizontalScroll()).toBe(true);
  await page.goto(`/utrace/run?bundle=${BUNDLE_DIR}bundle.json`);
  await expectOverview(page);
  expect(await noHorizontalScroll()).toBe(true);
  await page.screenshot({ path: testInfo.outputPath("run-overview-narrow.png"), fullPage: true });
  await page.getByRole("button", { name: "Open W1 in workspace" }).click();
  await expect(page.locator("[data-run-workspace] [data-utrace-dashboard-ready]")).toBeVisible();
  await page.screenshot({ path: testInfo.outputPath("run-workspace-narrow.png"), fullPage: true });
});

test("home page links to the run view", async ({ page }) => {
  await page.goto("/");
  await page.getByRole("link", { name: "Open run bundle" }).click();
  await expect(page).toHaveURL(/\/utrace\/run$/);
  await expect(page.getByRole("heading", { name: /Read the whole run/ })).toBeVisible();
});
