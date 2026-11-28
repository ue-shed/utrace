/**
 * A horizontal time scale made of disjoint segments separated by fixed-width
 * gaps. A slice keeps a few windows of a long run; drawing them on a linear
 * scale would make the windows slivers and the discarded time look like idle
 * time. Each segment gets an equal share of the width instead, and the gaps
 * are drawn as explicit "not kept" breaks.
 */
export type ScaleSegment = { start: number; end: number };

export type SegmentedScale = {
  toX(cycle: number): number;
  /** Cycles inside a gap snap to the nearer segment edge. */
  toCycle(x: number): number;
  segments: { start: number; end: number; x0: number; x1: number }[];
  gaps: { startCycle: number; endCycle: number; x0: number; x1: number }[];
};

export function createSegmentedScale(
  input: readonly ScaleSegment[],
  left: number,
  width: number,
  gapPx: number,
): SegmentedScale {
  const sorted = [...input]
    .filter((segment) => segment.end > segment.start)
    .sort((a, b) => a.start - b.start);
  const count = Math.max(1, sorted.length);
  const gap = sorted.length > 1 ? Math.min(gapPx, width / (count * 4)) : 0;
  const share = Math.max(1, (width - gap * (count - 1)) / count);
  const segments = sorted.map((segment, index) => {
    const x0 = left + index * (share + gap);
    return { ...segment, x0, x1: x0 + share };
  });
  const gaps = segments.slice(1).map((segment, index) => ({
    startCycle: segments[index].end,
    endCycle: segment.start,
    x0: segments[index].x1,
    x1: segment.x0,
  }));
  const toX = (cycle: number): number => {
    if (!segments.length) return left;
    // First segment whose end is at or after the cycle.
    let low = 0;
    let high = segments.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (segments[middle].end < cycle) low = middle + 1;
      else high = middle;
    }
    if (low >= segments.length) return segments[segments.length - 1].x1;
    const segment = segments[low];
    if (cycle < segment.start) {
      // In the gap before this segment (or before the first one).
      return low === 0 ? segment.x0 : (segments[low - 1].x1 + segment.x0) / 2;
    }
    return (
      segment.x0 +
      ((cycle - segment.start) / (segment.end - segment.start)) * (segment.x1 - segment.x0)
    );
  };
  const toCycle = (x: number): number => {
    if (!segments.length) return 0;
    for (let index = 0; index < segments.length; index += 1) {
      const segment = segments[index];
      if (x < segment.x0) {
        if (index === 0) return segment.start;
        const previous = segments[index - 1];
        return x - previous.x1 < segment.x0 - x ? previous.end : segment.start;
      }
      if (x <= segment.x1) {
        return (
          segment.start +
          ((x - segment.x0) / Math.max(1e-9, segment.x1 - segment.x0)) *
            (segment.end - segment.start)
        );
      }
    }
    return segments[segments.length - 1].end;
  };
  return { toX, toCycle, segments, gaps };
}
