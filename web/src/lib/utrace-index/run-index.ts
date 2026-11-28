/**
 * What the run view reads from an index before anything is clicked: the
 * frame table, the embedded digest and the bookmarks. Three small sections,
 * read in parallel right after the manifest.
 */
import { parseDigest, type TraceDigest } from "../run-bundle/digest";
import type { FrameSeriesPoint } from "../run-bundle/view";
import type { FrameTimingSummary } from "../types";
import type { IndexHandle } from "./client";
import type { RangeIo } from "./range-source";
import type { IndexBookmarks, IndexFrame, IndexFrameType } from "./types";

export type IndexOverview = {
  frames: IndexFrame[];
  digest?: TraceDigest;
  /** Why there is no digest, when there is none. */
  digestProblem?: string;
  bookmarks?: IndexBookmarks;
  /** Index reads up to this point (opening included). */
  io: RangeIo;
};

export const OVERVIEW_BOOKMARK_LIMIT = 500;

export async function loadIndexOverview(handle: IndexHandle, signal?: AbortSignal): Promise<IndexOverview> {
  const hasDigest = handle.hasSection("digest");
  const [frames, digestText, bookmarks] = await Promise.all([
    handle.request({ kind: "frames" }, { signal }),
    hasDigest ? handle.request({ kind: "digest" }, { signal, maxBytes: Infinity }) : Promise.resolve(undefined),
    handle.hasSection("bookmarks")
      ? handle.request({ kind: "bookmarks", limit: OVERVIEW_BOOKMARK_LIMIT }, { signal })
      : Promise.resolve(undefined),
  ]);
  let digest: TraceDigest | undefined;
  let digestProblem: string | undefined;
  if (!hasDigest) {
    digestProblem = "This index was built without a digest (--no-digest), so there are no findings, regimes or windows. Frames, tracks and timers still work.";
  } else {
    try {
      digest = parseDigest(digestText?.data);
    } catch (error) {
      digestProblem = `The digest embedded in this index could not be read: ${error instanceof Error ? error.message : String(error)}`;
    }
  }
  return { frames: frames.data, digest, digestProblem, bookmarks: bookmarks?.data, io: handle.io };
}

export function frameTypeWire(type: IndexFrameType): number {
  if (type === "game") return 0;
  if (type === "rendering") return 1;
  return type.other;
}

/** Index frames in the shape the timing workspace's navigator reads. */
export function frameSummaries(frames: readonly IndexFrame[], cycleFrequency?: number): FrameTimingSummary[] {
  return frames.map((frame) => ({
    frame_number: frame.frame_number,
    frame_type: frameTypeWire(frame.frame_type),
    begin_cycle: frame.begin_cycle,
    end_cycle: frame.end_cycle,
    duration_cycles: frame.duration_cycles,
    duration_seconds:
      frame.duration_ms != null
        ? frame.duration_ms / 1000
        : cycleFrequency
          ? frame.duration_cycles / cycleFrequency
          : undefined,
    gpu_submitted_work_count: frame.gpu_submitted_work_count,
    gpu_submitted_work_cycles: frame.gpu_submitted_work_cycles,
  }));
}

export type IndexFrameSeries = {
  points: FrameSeriesPoint[];
  /** The Game frame behind each point. */
  frames: IndexFrame[];
  originCycle: number;
  rangeSeconds: number;
  frequency: number;
};

/**
 * Game frames as the run chart draws them, in seconds from the digest's range
 * start (or the first Game frame), with each frame's regime when the digest
 * has regimes.
 */
export function indexFrameSeries(
  allFrames: readonly IndexFrame[],
  cycleFrequency: number | undefined,
  digest?: TraceDigest,
): IndexFrameSeries {
  const frequency = cycleFrequency && cycleFrequency > 0 ? cycleFrequency : 0;
  let frames = allFrames.filter((frame) => frame.frame_type === "game");
  if (digest) {
    frames = frames.filter(
      (frame) => frame.begin_cycle >= digest.range.start_cycle && frame.begin_cycle < digest.range.end_cycle,
    );
  }
  const originCycle = digest?.range.start_cycle ?? frames[0]?.begin_cycle ?? 0;
  const endCycle = digest?.range.end_cycle ?? frames[frames.length - 1]?.end_cycle ?? originCycle;
  const regimes = digest?.regimes.regimes ?? [];
  let regime = 0;
  const points = frames.map((frame, index): FrameSeriesPoint => {
    while (regime + 1 < regimes.length && frame.begin_cycle >= regimes[regime + 1].start_cycle) regime += 1;
    const ms = frame.duration_ms ?? (frequency ? (frame.duration_cycles * 1000) / frequency : frame.duration_cycles);
    return {
      frame: index,
      t: frequency ? (frame.begin_cycle - originCycle) / frequency : index,
      ms,
      gpuMs: frequency ? (frame.gpu_submitted_work_cycles * 1000) / frequency : 0,
      regime: regimes.length ? regime : -1,
    };
  });
  return {
    points,
    frames,
    originCycle,
    rangeSeconds: frequency ? (endCycle - originCycle) / frequency : frames.length,
    frequency,
  };
}

/** Nearest-rank percentile of frame times, for a run without a digest. */
export function percentileMs(points: readonly FrameSeriesPoint[], fraction: number): number | undefined {
  if (!points.length) return undefined;
  const sorted = points.map((point) => point.ms).sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.max(0, Math.ceil(fraction * sorted.length) - 1))];
}
