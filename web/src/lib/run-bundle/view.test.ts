import { describe, expect, it } from "vitest";
import { createSegmentedScale } from "../segmented-scale";
import { parseDigest, type CallTree, type SelectedWindow, type ThreadTimers, type TimerTable } from "./digest";
import {
  callTreeRows,
  clampToWindow,
  defaultExpanded,
  describeReason,
  evidenceLabel,
  fitLabel,
  frameSeries,
  framesInsideWindows,
  orderedThreads,
  rangeBoundLabel,
  timerTableView,
  windowForRange,
  windowViews,
} from "./view";
import { digestJson } from "./test-fixtures";

const digest = () => parseDigest(digestJson());

const window = (start: number, end: number, reasons: SelectedWindow["reasons"]): SelectedWindow => ({
  start_cycle: start,
  end_cycle: end,
  window: `${start}:${end}`,
  duration_ms: (end - start) / 1000,
  frames: [],
  includes_following_frame: true,
  reasons,
});

const WINDOWS = windowViews([
  window(5000, 6000, [{ kind: "near_p95", frame: 9, frame_ms: 30, p95_ms: 29 }]),
  window(1000, 2000, [
    { kind: "regime_representative", regime: 0, frame: 1, frame_ms: 16, regime_median_ms: 16.2 },
    { kind: "worst_frame", frame: 1, frame_ms: 90.5 },
  ]),
  window(9000, 9500, [{ kind: "something_new" }]),
]);

describe("windows", () => {
  it("orders windows in time and leads with the most telling reason", () => {
    expect(WINDOWS.map((entry) => entry.label)).toEqual(["W1", "W2", "W3"]);
    expect(WINDOWS[0].startCycle).toBe(1000);
    expect(WINDOWS[0].headline).toBe("Worst frame · 90.5 ms");
    expect(WINDOWS[0].reasons[0]).toBe("Worst frame in range: frame 2 took 90.50 ms");
    expect(WINDOWS[0].reasons[1]).toContain("Typical frame of regime 1");
    expect(WINDOWS[1].headline).toBe("Near p95 · 30.0 ms");
    expect(WINDOWS[2].headline).toBe("something new");
    expect(describeReason({ kind: "something_new" })).toContain("something new");
  });

  it("limits ranges to one window so gaps are never queried", () => {
    expect(clampToWindow(WINDOWS, 1200, 1800)).toMatchObject({ startCycle: 1200, endCycle: 1800, clamped: false });
    // Spans W1 and W2: keep the window holding most of the range.
    const spanning = clampToWindow(WINDOWS, 1900, 5900)!;
    expect(spanning.window.label).toBe("W2");
    expect(spanning).toMatchObject({ startCycle: 5000, endCycle: 5900, clamped: true });
    // Entirely in a gap: snap to the nearest window.
    expect(clampToWindow(WINDOWS, 7000, 7100)).toMatchObject({ startCycle: 5000, endCycle: 6000, clamped: true });
    expect(clampToWindow([], 1, 2)).toBeUndefined();
    expect(windowForRange(WINDOWS, 9100, 9200)?.label).toBe("W3");
  });

  it("hides frames that only touch a window", () => {
    const frames = [
      { begin_cycle: 900, end_cycle: 1000 },
      { begin_cycle: 1000, end_cycle: 1500 },
      { begin_cycle: 1500, end_cycle: 2000 },
      { begin_cycle: 2000, end_cycle: 2400 },
      { begin_cycle: 5500, end_cycle: 6200 },
    ];
    const { inside, edge } = framesInsideWindows(frames, WINDOWS);
    expect(inside).toEqual([frames[1], frames[2]]);
    expect(edge).toBe(3);
  });
});

describe("timer tables", () => {
  const table: TimerTable = {
    frames: 4,
    calls: 40,
    traced_ms: 100,
    busy_ms: 90,
    waiting_ms: 8,
    looking_for_work_ms: 2,
    evidence: { grade: "bounded_top_n", emitted: 2, total: 9 },
    rows: [
      { name: "A", calls: 8, incl_ms: 60, self_ms: 40, calls_per_frame: 2, incl_ms_per_frame: 15, self_ms_per_frame: 10 },
      { name: "B", calls: 4, incl_ms: 20, self_ms: 20 },
    ],
    remainder: { rows: 7, calls: 28, self_ms: 40, self_ms_per_frame: 10 },
  };

  it("switches between totals and per-frame values and keeps the remainder honest", () => {
    const total = timerTableView(table, "total");
    expect(total.rows[0]).toMatchObject({ name: "A", calls: 8, inclMs: 60, selfMs: 40, selfShare: 0.4 });
    expect(total.remainder).toMatchObject({ rows: 7, selfMs: 40, selfShare: 0.4 });
    const rowsPlusRemainder = total.rows.reduce((sum, row) => sum + row.selfMs, 0) + total.remainder!.selfMs;
    expect(rowsPlusRemainder).toBe(total.tracedMs);
    const perFrame = timerTableView(table, "per_frame");
    expect(perFrame.rows[0]).toMatchObject({ calls: 2, inclMs: 15, selfMs: 10 });
    // Rows without per-frame fields are derived from totals.
    expect(perFrame.rows[1]).toMatchObject({ calls: 1, inclMs: 5, selfMs: 5 });
    expect(perFrame.remainder).toMatchObject({ calls: 7, selfMs: 10 });
    expect(perFrame.tracedMs).toBe(25);
    expect(perFrame.exact).toBe(false);
    expect(perFrame.evidence).toContain("Top 2 of 9");
  });

  it("flags per-frame values for spans without frames", () => {
    const view = timerTableView({ ...table, frames: 0 }, "per_frame");
    expect(view.perFrameUnavailable).toBe(true);
    expect(Number.isNaN(view.rows[1].selfMs)).toBe(true);
  });

  it("labels evidence grades", () => {
    expect(evidenceLabel({ grade: "exact" })).toEqual({ text: "Exact: every scope is listed", exact: true });
    expect(evidenceLabel({ grade: "future_grade" }).exact).toBe(false);
    const complete = evidenceLabel({
      grade: "complete_above_threshold",
      min_share: 0.00001,
      min_ms: 0.5,
      emitted: 3,
      total: 9,
    });
    expect(complete.exact).toBe(false);
    expect(complete.text).toContain("at least 0.5 ms");
  });

  it("orders game, render and RHI first, then busiest threads", () => {
    const thread = (name: string, role: string, traced: number): ThreadTimers => ({
      thread: name,
      role,
      name_source: "thread_info",
      range: { ...table, traced_ms: traced },
      regimes: [],
    });
    const ordered = orderedThreads([
      thread("Worker 1", "worker", 5),
      thread("RHIThread", "rhi", 1),
      thread("Worker 2", "worker", 50),
      thread("GameThread", "game", 2),
      thread("RenderThread 0", "render", 3),
    ]);
    expect(ordered.map((entry) => entry.thread)).toEqual([
      "GameThread",
      "RenderThread 0",
      "RHIThread",
      "Worker 2",
      "Worker 1",
    ]);
  });
});

describe("call trees", () => {
  const tree: CallTree = {
    thread: "GameThread",
    role: "game",
    regime: 0,
    frames: 2,
    traced_ms: 100,
    min_share: 0.01,
    depth_limit: 256,
    aggregated_nodes: 5,
    evidence: { grade: "pruned_by_share" },
    nodes: [
      { depth: 0, kind: "scope", name: "Frame", calls: 2, incl_ms: 100, self_ms: 10, pruned_children_ms: 5 },
      { parent: 0, depth: 1, kind: "scope", name: "Tick", calls: 2, incl_ms: 60, self_ms: 20, pruned_children_ms: 0 },
      { parent: 1, depth: 2, kind: "scope", name: "Physics", calls: 4, incl_ms: 40, self_ms: 40, pruned_children_ms: 0 },
      { parent: 0, depth: 1, kind: "scope", name: "Draw", calls: 2, incl_ms: 25, self_ms: 25, pruned_children_ms: 0 },
    ],
  };

  it("flattens expanded nodes depth first", () => {
    const rows = callTreeRows(tree, defaultExpanded(tree, 1), "total");
    // Pruned children are summarised after the node's listed children.
    expect(rows.map((row) => row.name)).toEqual(["Frame", "Tick", "Draw", "smaller children"]);
    expect(rows[3]).toMatchObject({ pruned: true, depth: 1, inclMs: 5, share: 0.05 });
    expect(rows[1]).toMatchObject({ hasChildren: true, expanded: false, share: 0.6 });
    const all = callTreeRows(tree, new Set([0, 1]), "per_frame");
    expect(all.map((row) => row.name)).toEqual(["Frame", "Tick", "Physics", "Draw", "smaller children"]);
    expect(all[2]).toMatchObject({ calls: 2, inclMs: 20 });
    expect(all[0].prunedMs).toBe(2.5);
  });

  it("shows search hits with their ancestors", () => {
    const rows = callTreeRows(tree, new Set(), "total", "phys");
    expect(rows.map((row) => [row.name, row.match])).toEqual([
      ["Frame", false],
      ["Tick", false],
      ["Physics", true],
    ]);
  });
});

describe("frame series and labels", () => {
  it("places frames in seconds from the range start with their regime", () => {
    const series = frameSeries(digest());
    expect(series).toHaveLength(3);
    expect(series[1]).toMatchObject({ frame: 1, ms: 100, regime: 0 });
    expect(series[1].t).toBeCloseTo(0.1);
  });

  it("fits regime labels to their band", () => {
    const labels = ["R1 · 167.7 ms median · steady", "R1 · 168 ms", "R1"];
    expect(fitLabel(400, labels)).toBe(labels[0]);
    expect(fitLabel(90, labels)).toBe("R1 · 168 ms");
    expect(fitLabel(25, labels)).toBe("R1");
    expect(fitLabel(10, labels)).toBeUndefined();
  });

  it("names range bounds", () => {
    expect(rangeBoundLabel({ source: "bookmark", cycle: 1, message: "Measuring" })).toBe("bookmark “Measuring”");
    expect(rangeBoundLabel({ source: "first_game_frame_begin", cycle: 1 })).toBe("first Game frame");
  });
});

describe("segmented scale", () => {
  const scale = createSegmentedScale(
    [
      { start: 5000, end: 6000 },
      { start: 1000, end: 2000 },
    ],
    50,
    1000,
    20,
  );

  it("gives each window an equal share with a gap between", () => {
    expect(scale.segments.map((segment) => [segment.x0, segment.x1])).toEqual([
      [50, 540],
      [560, 1050],
    ]);
    expect(scale.gaps).toEqual([{ startCycle: 2000, endCycle: 5000, x0: 540, x1: 560 }]);
    expect(scale.toX(1000)).toBe(50);
    expect(scale.toX(1500)).toBe(295);
    expect(scale.toX(5500)).toBe(805);
  });

  it("puts gap cycles in the gap and snaps pointer positions to windows", () => {
    expect(scale.toX(3000)).toBe(550);
    expect(scale.toX(10)).toBe(50);
    expect(scale.toX(99999)).toBe(1050);
    expect(scale.toCycle(295)).toBe(1500);
    expect(scale.toCycle(545)).toBe(2000);
    expect(scale.toCycle(558)).toBe(5000);
    expect(scale.toCycle(0)).toBe(1000);
    expect(scale.toCycle(2000)).toBe(6000);
  });

  it("uses the full width for a single window", () => {
    const single = createSegmentedScale([{ start: 0, end: 10 }], 0, 100, 20);
    expect(single.gaps).toEqual([]);
    expect(single.toX(5)).toBe(50);
  });
});
