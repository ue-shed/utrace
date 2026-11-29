/**
 * Where the timing workspace gets range data from.
 *
 * Two providers answer the same questions: a WASM session that parsed a
 * whole capture (or a slice) in this browser, and a `.utidx` index read by
 * byte ranges. The workspace and its panels only see this interface.
 */
import {
  queryUtraceGpuTimelineWithWasm,
  queryUtraceTimelineWithWasm,
  queryUtraceTimerStatsWithWasm,
} from "./wasm-worker-client";
import type { IndexHandle } from "./utrace-index/client";
import type { IndexButterfly, IndexInstances, ScopeSelector } from "./utrace-index/types";
import type { UtraceGpuTimelineQuery, UtraceTimelineQuery, UtraceTimerStatsQuery } from "./types";

export type RangeQuery = {
  start_cycle: number;
  end_cycle: number;
  thread?: number;
  search?: string;
  limit: number;
};

export type TimerStatsRequest = RangeQuery & { group_by: "identity" | "timer" };

export type QueryOptions = {
  signal?: AbortSignal;
  /** Index only: bytes the query may read (`Infinity` for no bound). */
  maxBytes?: number;
};

/** Scope questions only an index answers without a full parse. */
export interface ScopeQueries {
  /** Instances longest first, each with its enclosing scopes. */
  instances(
    query: { scope: ScopeSelector; start_cycle?: number; end_cycle?: number; thread?: number; limit: number },
    options?: QueryOptions,
  ): Promise<IndexInstances>;
  /** Callers and callees, with time clipped to the range. */
  butterfly(
    query: { scope: ScopeSelector; start_cycle?: number; end_cycle?: number; thread?: number; limit: number },
    options?: QueryOptions,
  ): Promise<IndexButterfly>;
}

export interface TimingDataProvider {
  readonly kind: "session" | "index";
  /** Identifies the data behind the provider; cached answers are keyed by it. */
  readonly key: string;
  /** The longest visible intervals of a range, with the exact total count. */
  timeline(query: RangeQuery, options?: QueryOptions): Promise<UtraceTimelineQuery>;
  /** Every interval of the range aggregated per timer. */
  timerStats(query: TimerStatsRequest, options?: QueryOptions): Promise<UtraceTimerStatsQuery>;
  gpuFrame(frameNumber: number, limit: number, options?: QueryOptions): Promise<UtraceGpuTimelineQuery>;
  readonly scopes?: ScopeQueries;
  /**
   * True when the provider reads only what a range needs, so a zoomed-in
   * viewport is worth re-querying for finer detail.
   */
  readonly refinesViewport: boolean;
}

export function sessionProvider(sessionId: string): TimingDataProvider {
  return {
    kind: "session",
    key: `session:${sessionId}`,
    refinesViewport: false,
    async timeline(query) {
      return (await queryUtraceTimelineWithWasm({ sessionId, options: query })).data;
    },
    async timerStats(query) {
      return (await queryUtraceTimerStatsWithWasm({ sessionId, options: query })).data;
    },
    async gpuFrame(frameNumber, limit) {
      return (await queryUtraceGpuTimelineWithWasm({ sessionId, options: { frame_number: frameNumber, limit } })).data;
    },
  };
}

let indexKeys = 0;
const keys = new WeakMap<IndexHandle, string>();

export function indexProvider(handle: IndexHandle): TimingDataProvider {
  let key = keys.get(handle);
  if (!key) {
    key = `index:${++indexKeys}`;
    keys.set(handle, key);
  }
  const envelope = { schema_version: 2, status: "ok" as const, path: handle.label };
  const rangeFields = (query: { start_cycle?: number; end_cycle?: number }) =>
    query.start_cycle != null && query.end_cycle != null
      ? { start_cycle: query.start_cycle, end_cycle: query.end_cycle }
      : {};
  const hasScopes = handle.manifest.sections.some((section) => section.kind === "scope_directory");
  return {
    kind: "index",
    key,
    refinesViewport: true,
    async timeline(query, options) {
      const answer = await handle.request({ kind: "overview", ...query }, options);
      return { ...envelope, timeline: answer.data.timeline };
    },
    async timerStats(query, options) {
      const answer = await handle.request({ kind: "timer_stats", ...query }, options);
      return { ...envelope, timer_stats: answer.data };
    },
    async gpuFrame(frameNumber, limit, options) {
      const answer = await handle.request({ kind: "gpu_frame", frame_number: frameNumber, limit }, options);
      return { ...envelope, timeline: answer.data };
    },
    ...(hasScopes
      ? {
          scopes: {
            async instances(query, options) {
              const answer = await handle.request(
                { kind: "instances", scope: query.scope, thread: query.thread, limit: query.limit, ...rangeFields(query) },
                options,
              );
              return answer.data;
            },
            async butterfly(query, options) {
              const answer = await handle.request(
                { kind: "butterfly", scope: query.scope, thread: query.thread, limit: query.limit, ...rangeFields(query) },
                options,
              );
              return answer.data;
            },
          },
        }
      : {}),
  };
}
