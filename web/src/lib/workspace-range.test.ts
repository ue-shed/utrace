import { describe, expect, it } from "vitest";
import { markerSelectionBounds } from "./workspace-range";
import { frameSelectionForAnalysisSelection } from "./analysis-range";
import type { FrameTimingSummary } from "./types";

const marker = (
  id: number,
  begin: number,
  end: number,
): FrameTimingSummary => ({
  frame_number: id,
  begin_cycle: begin,
  end_cycle: end,
  frame_type: 0,
  duration_cycles: end - begin,
  gpu_submitted_work_count: 0,
  gpu_submitted_work_cycles: 0,
});
describe("workspace frame selections", () => {
  it("does not highlight neighboring markers that only touch a selection boundary", () => {
    expect(
      frameSelectionForAnalysisSelection(
        [marker(0, 100, 200), marker(1, 200, 300)],
        { kind: "cycles", startCycle: 100, endCycle: 200 },
      ),
    ).toEqual({ startFrame: 0, endFrame: 0 });
  });
  it("uses the selected marker clocks including sparse IDs and unordered input", () => {
    expect(
      markerSelectionBounds(
        [marker(22, 300, 410), marker(8, 100, 160), marker(10, 150, 260)],
        { startFrame: 8, endFrame: 10 },
      ),
    ).toEqual({ startCycle: 100, endCycle: 260 });
  });
  it("rejects absent and zero-length ranges instead of showing stale statistics", () => {
    const frames = [marker(1, 100, 100)];
    expect(markerSelectionBounds(frames, null)).toBeNull();
    expect(
      markerSelectionBounds(frames, { startFrame: 1, endFrame: 1 }),
    ).toBeNull();
    expect(
      markerSelectionBounds(frames, { startFrame: 2, endFrame: 3 }),
    ).toBeNull();
  });
});
