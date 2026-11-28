import type { FrameSelection } from "./frame-selection";
import type { FrameTimingSummary } from "./types";

/** Frame marker IDs need not match CPU metadata's frame IDs. Use marker clocks. */
export function markerSelectionBounds(
  markers: readonly FrameTimingSummary[],
  selection: FrameSelection | null,
): { startCycle: number; endCycle: number } | null {
  if (!selection) return null;
  let startCycle = Infinity;
  let endCycle = -Infinity;
  for (const frame of markers) {
    if (
      frame.frame_number < selection.startFrame ||
      frame.frame_number > selection.endFrame
    )
      continue;
    startCycle = Math.min(startCycle, frame.begin_cycle);
    endCycle = Math.max(endCycle, frame.end_cycle);
  }
  return Number.isSafeInteger(startCycle) &&
    Number.isSafeInteger(endCycle) &&
    startCycle >= 0 &&
    endCycle > startCycle
    ? { startCycle, endCycle }
    : null;
}
