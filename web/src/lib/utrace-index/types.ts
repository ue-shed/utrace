/**
 * Shapes of `.utidx` answers as the WASM binding returns them
 * (`src/wasm/index.rs`, `src/utrace_index/model.rs`).
 */
import type {
  CpuTimerStatsRow,
  GpuTimelineDashboard,
  UtraceTimelineQuery,
  UtraceTimerStatsQuery,
} from "../types";

export type IndexThread = {
  thread_id: number;
  name: string;
  first_page: number;
  page_count: number;
  begin_count: number;
  completed_scope_count: number;
  begin_cycle: number;
  end_cycle: number;
};

export type IndexSectionKind =
  | "pages"
  | "spec_catalog"
  | "frames"
  | "bookmarks"
  | "log_messages"
  | "gpu_pages"
  | "digest"
  | "dashboard"
  | "inventory"
  | (string & {});

export type IndexSection = {
  kind: IndexSectionKind;
  codec: string;
  offset: number;
  stored_len: number;
  raw_len: number;
  item_count: number;
};

export type IndexManifest = {
  format_version: number;
  page_version: number;
  builder: string;
  source: { name: string; bytes: number };
  cycle_frequency?: number;
  begin_cycle?: number;
  end_cycle?: number;
  kept_windows: CycleRange[];
  begin_count: number;
  completed_scope_count: number;
  page_count: number;
  entry_count: number;
  sections: IndexSection[];
  threads: IndexThread[];
  levels: { threshold_cycles: number; row_count: number }[];
};

export type IndexFrameType = "game" | "rendering" | { other: number };

export type IndexFrame = {
  frame_type: IndexFrameType;
  frame_number: number;
  begin_cycle: number;
  end_cycle: number;
  duration_cycles: number;
  duration_ms?: number;
  gpu_submitted_work_count: number;
  gpu_submitted_work_cycles: number;
};

export type CpuTimeline = UtraceTimelineQuery["timeline"];

export type OverviewSource =
  | { kind: "level"; level: number; threshold_cycles: number; rows_read: number }
  | { kind: "pages" };

export type IndexOverview = { source: OverviewSource; timeline: CpuTimeline };

export type ScopeMatch = {
  spec_ids: number[];
  names: string[];
  trace_instance_count: number;
  specs_with_instance_rows: number;
};

export type ScopeInstance = {
  thread_id: number;
  spec_id: number;
  name: string;
  begin_cycle: number;
  end_cycle: number;
  duration_cycles: number;
  duration_ms?: number;
  terminated: boolean;
  depth: number;
  /** Enclosing scopes, outermost first. */
  ancestors: string[];
  ancestors_truncated: boolean;
};

export type CycleRange = { start_cycle: number; end_cycle: number };

export type IndexInstances = {
  scope: ScopeMatch;
  range?: CycleRange;
  instance_count: number;
  total_duration_cycles: number;
  total_duration_ms?: number;
  truncated: boolean;
  instances: ScopeInstance[];
};

export type EdgeRow = {
  spec_id?: number;
  name: string;
  count: number;
  inclusive_cycles: number;
  inclusive_ms?: number;
};

export type IndexButterfly = {
  scope: ScopeMatch;
  range: CycleRange;
  instance_count: number;
  inclusive_cycles: number;
  self_cycles: number;
  inclusive_ms?: number;
  self_ms?: number;
  caller_count: number;
  callers_truncated: boolean;
  callers: EdgeRow[];
  callee_count: number;
  callees_truncated: boolean;
  callees: EdgeRow[];
};

export type IndexBookmarks = {
  range?: CycleRange;
  bookmark_count: number;
  truncated: boolean;
  bookmarks: { cycle: number; message: string }[];
};

export type IndexLogs = {
  range?: CycleRange;
  message_count: number;
  truncated: boolean;
  messages: { cycle: number; category: string; verbosity: string; format: string; message: string }[];
};

export type GpuIntervalRow = {
  queue_id: number;
  kind: string;
  spec_id?: number;
  name: string;
  start_timestamp: number;
  end_timestamp: number;
  duration: number;
  frame_number?: number;
};

export type IndexGpuRange = {
  range?: CycleRange;
  queue_count: number;
  interval_count: number;
  truncated: boolean;
  intervals: GpuIntervalRow[];
};

/** Requests the binding accepts (`IndexRequestInput`). */
export type ScopeSelector = { name: string } | { contains: string } | { spec_id: number };

type RangeFields = { start_cycle?: number; end_cycle?: number };

export type IndexRequest =
  | { kind: "manifest" }
  | { kind: "frames" }
  | ({ kind: "overview" | "intervals"; thread?: number; search?: string; limit?: number } & RangeFields)
  | ({ kind: "timer_stats"; thread?: number; search?: string; limit?: number; group_by?: "identity" | "timer" } & Required<RangeFields>)
  | ({ kind: "instances"; scope: ScopeSelector; thread?: number; limit?: number; max_ancestors?: number } & RangeFields)
  | ({ kind: "butterfly"; scope: ScopeSelector; thread?: number; limit?: number } & RangeFields)
  | ({ kind: "bookmarks" | "logs"; limit?: number } & RangeFields)
  | { kind: "gpu_intervals"; start_timestamp?: number; end_timestamp?: number; queue?: number; limit?: number }
  | { kind: "gpu_frame"; frame_number: number; limit?: number }
  | { kind: "digest" | "dashboard" | "inventory" };

export type IndexResultFor<R extends IndexRequest["kind"]> = R extends "manifest"
  ? IndexManifest
  : R extends "frames"
    ? IndexFrame[]
    : R extends "overview"
      ? IndexOverview
      : R extends "intervals"
        ? CpuTimeline
        : R extends "timer_stats"
          ? UtraceTimerStatsQuery["timer_stats"]
          : R extends "instances"
            ? IndexInstances
            : R extends "butterfly"
              ? IndexButterfly
              : R extends "bookmarks"
                ? IndexBookmarks
                : R extends "logs"
                  ? IndexLogs
                  : R extends "gpu_intervals"
                    ? IndexGpuRange
                    : R extends "gpu_frame"
                      ? GpuTimelineDashboard
                      : unknown;

/** The binding's response kind for each request kind. */
export const RESPONSE_KIND: Record<IndexRequest["kind"], string> = {
  manifest: "manifest",
  frames: "frames",
  overview: "overview",
  intervals: "intervals",
  timer_stats: "timer_stats",
  instances: "instances",
  butterfly: "butterfly",
  bookmarks: "bookmarks",
  logs: "logs",
  gpu_intervals: "gpu_intervals",
  gpu_frame: "gpu_frame",
  digest: "json",
  dashboard: "json",
  inventory: "json",
};

export type { CpuTimerStatsRow };
