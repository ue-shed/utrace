import type { JsonObject } from "./index.js";

type WasmModule = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;
export type IndexWasmInput = WasmModule | Promise<WasmModule>;
export function initIndexReader(module?: IndexWasmInput): Promise<void>;

/** Low-level index session. Initialize WASM before constructing it. */
export class UtraceIndexSession {
  constructor(filename: string, indexBytes: number);
  /** Advance the JSON request. Returns a JSON step tagged with type "need" or "done". */
  run(requestJson: string): string;
  supply(offset: number, bytes: Uint8Array): void;
  /** Drop supplied buffers while retaining decoded catalogs. */
  release(): void;
  /** Returns JSON with requests, round_trips, and bytes. */
  stats(): string;
  free(): void;
}

export type ByteRange = { offset: number; len: number };
export type RangeIo = {
  requests: number;
  rounds: number;
  bytes: number;
  cachedBytes: number;
  ms: number;
};
export type RangeErrorKind = "range-ignored" | "network" | "http" | "short-read" | "changed" | "budget" | "headers";
export class RangeSourceError extends Error {
  readonly kind: RangeErrorKind;
  readonly neededBytes?: number;
  constructor(kind: RangeErrorKind, message: string, neededBytes?: number);
}

export interface RangeBackend {
  readonly label: string;
  readonly coalesceGap: number;
  /** Optional returned bytes start at size minus tail.length. Honor maxTailBytes when provided. */
  open(signal?: AbortSignal, maxTailBytes?: number): Promise<{ size: number; tail?: Uint8Array }>;
  read(offset: number, len: number, signal?: AbortSignal): Promise<Uint8Array>;
}
export function urlBackend(url: string, fetchImpl?: typeof fetch): RangeBackend;
export function fileBackend(file: File | Blob, label?: string): RangeBackend;
/** Keep the input bytes unchanged while the index is open. */
export function bufferBackend(bytes: Uint8Array, label?: string): RangeBackend;

export type RangeSourceOptions = { cacheBytes?: number; maxReadBytes?: number };
export type ReadBudget = { remaining: number; limit: number };
export type ReadGroup = ByteRange & { members: ByteRange[] };
export function coalesce(
  ranges: readonly ByteRange[],
  gap: number,
  maxLen: number,
  bridgeable?: (from: number, to: number) => boolean,
): ReadGroup[];
export class ByteRangeSource {
  constructor(backend: RangeBackend, options?: RangeSourceOptions);
  readonly label: string;
  readonly size: number;
  readonly io: RangeIo;
  readonly cachedBytes: number;
  open(signal?: AbortSignal, budget?: ReadBudget): Promise<number>;
  plan(ranges: readonly ByteRange[]): ReadGroup[];
  /** Returned views may reference cached bytes. Treat them as read-only. */
  read(ranges: readonly ByteRange[], options?: { signal?: AbortSignal; budget?: ReadBudget }): Promise<Uint8Array[]>;
}

export type CycleRange = { start_cycle: number; end_cycle: number };
type OptionalRange = CycleRange | { start_cycle?: never; end_cycle?: never };
export type RangeQuery = OptionalRange & { limit?: number };
export type IntervalQuery = RangeQuery & { thread?: number; search?: string };
export type OverviewQuery = IntervalQuery & {
  /** Allow an upper-bound count when an overview level answers the query. */
  approximate_count?: boolean;
};
export type TimerStatsQuery = CycleRange & { thread?: number; search?: string; limit?: number; group_by?: "identity" | "timer" };
export type ScopeSelector = { name: string } | { contains: string } | { spec_id: number };
export type ScopeQuery = RangeQuery & { scope: ScopeSelector; thread?: number };
export type InstanceQuery = ScopeQuery & { max_ancestors?: number };
export type CallTreeQuery = CycleRange & {
  thread: number;
  max_depth?: number;
  max_children?: number;
  max_nodes?: number;
};
export type GpuIntervalQuery = (
  | { start_timestamp: number; end_timestamp: number }
  | { start_timestamp?: never; end_timestamp?: never }
) & { queue?: number; limit?: number };
export type GpuFrameQuery = { frame_number: number; limit?: number };

export type IndexCodec = "raw" | "lz4" | "deflate";

export type IndexManifest = {
  format_version: number;
  page_version: number;
  builder: string;
  source: { name: string; bytes: number; fingerprint: number; sample_hash: number };
  /** Exact fingerprint as fnv1a64: followed by 16 hex digits. */
  source_fingerprint: string;
  cycle_frequency?: number;
  begin_cycle?: number;
  end_cycle?: number;
  /** Half-open detail windows. An empty array means full capture. */
  kept_windows: CycleRange[];
  /**
   * Lossy builds (`--time-resolution-us`): every stored CPU cycle is a
   * multiple of this (at least 2). Absent when cycles are exact.
   */
  cycle_quantum?: number;
  /**
   * Lossy builds (`--min-scope-us`): CPU scopes shorter than `min_cycles`
   * were not stored; scope results report them as elided.
   */
  scope_elision?: { min_cycles: number; elided_scope_count: number };
  begin_count: number;
  completed_scope_count: number;
  dashboard_interval_count: number;
  page_count: number;
  entry_count: number;
  page_merge: number;
  scope_row_cap: number;
  blob_codec: IndexCodec;
  sections: { kind: string; codec: IndexCodec; offset: number; stored_len: number; raw_len: number; item_count: number }[];
  threads: {
    thread_id: number;
    name: string;
    first_page: number;
    page_count: number;
    begin_count: number;
    completed_scope_count: number;
    begin_cycle: number;
    end_cycle: number;
  }[];
  levels: { threshold_cycles: number; row_count: number }[];
};
export type IndexFrame = {
  frame_type: "game" | "rendering" | { other: number };
  frame_number: number;
  begin_cycle: number;
  end_cycle: number;
  duration_cycles: number;
  duration_ms?: number;
  gpu_submitted_work_count: number;
  gpu_submitted_work_cycles: number;
};
export type TimelineIndexInfo = {
  source_bytes: number;
  source_fingerprint: number;
  cycle_frequency?: number;
  total_interval_count: number;
  indexed_interval_count: number;
  truncated: boolean;
  begin_cycle?: number;
  end_cycle?: number;
};
type TimelineResult = {
  index: TimelineIndexInfo;
  begin_cycle: number;
  end_cycle: number;
  duration_seconds?: number;
  interval_count: number;
  truncated: boolean;
};
export type CpuIntervalRow = {
  thread_id: number;
  spec_id: number;
  name: string;
  start_cycle: number;
  end_cycle: number;
  duration: number;
  duration_seconds?: number;
  metadata_id?: number;
  rendered_name?: string;
};
export type IndexIntervals = TimelineResult & { intervals: CpuIntervalRow[] };
export type IndexOverview = {
  source: { kind: "pages" } | { kind: "level"; level: number; threshold_cycles: number; rows_read: number };
  timeline: IndexIntervals;
};
export type TimerStatsRow = {
  spec_id: number;
  metadata_id?: number;
  name: string;
  rendered_name?: string;
  overlap_count: number;
  begin_count: number;
  clipped_inclusive_cycles: number;
  clipped_inclusive_seconds?: number;
  clipped_self_cycles: number;
  clipped_self_seconds?: number;
};
export type IndexTimerStats = TimelineResult & {
  distinct_timer_count: number;
  /**
   * Lossy builds (`--min-scope-us`): present (true) when summaries of the
   * scopes too short to store were added to the counts and times, prorated
   * for pages only partly inside the range. The values are then estimates.
   */
  approximate?: true;
  timers: TimerStatsRow[];
};
export type ScopeMatch = {
  spec_ids: number[];
  names: string[];
  trace_instance_count: number;
  specs_with_instance_rows: number;
  /** Lossy builds: instances too short to store, not in `trace_instance_count`. */
  elided_instance_count?: number;
  /** Their total duration in exact cycles. */
  elided_duration_cycles?: number;
  /**
   * With a range or thread, the elided totals come from per-page summaries;
   * present (true) when pages only partly inside the range were prorated.
   */
  elided_approximate?: true;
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
  ancestors: string[];
  ancestors_truncated: boolean;
};
export type IndexInstances = {
  scope: ScopeMatch;
  range?: CycleRange;
  instance_count: number;
  total_duration_cycles: number;
  total_duration_ms?: number;
  truncated: boolean;
  instances: ScopeInstance[];
};
export type CallEdge = { spec_id?: number; name: string; count: number; inclusive_cycles: number; inclusive_ms?: number };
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
  callers: CallEdge[];
  callee_count: number;
  callees_truncated: boolean;
  callees: CallEdge[];
};
export type CallTreeNode = CallEdge & {
  spec_id: number;
  self_cycles: number;
  self_ms?: number;
  children?: CallTreeNode[];
  omitted_children?: number;
  omitted_inclusive_cycles?: number;
};
export type IndexCallTree = {
  range: CycleRange;
  thread_id: number;
  thread_name: string;
  inclusive_cycles: number;
  inclusive_ms?: number;
  node_count: number;
  returned_nodes: number;
  truncated: boolean;
  roots: CallTreeNode[];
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
  kind: "work" | "breadcrumb";
  spec_id?: number;
  name: string;
  start_timestamp: number;
  end_timestamp: number;
  duration: number;
};
export type IndexGpuIntervals = {
  range?: CycleRange;
  queue_count: number;
  interval_count: number;
  truncated: boolean;
  intervals: (GpuIntervalRow & { frame_number?: number })[];
};
export type IndexGpuFrame = {
  frame_number: number;
  begin_timestamp: number;
  end_timestamp: number;
  interval_count: number;
  truncated: boolean;
  intervals: GpuIntervalRow[];
};

export type IndexQueryOptions = {
  signal?: AbortSignal;
  /** Limit on backend bytes, including coalescing gaps. Defaults to 24 MiB at open. Use Infinity to disable it. */
  maxBytes?: number;
};
export type OpenIndexOptions = RangeSourceOptions & IndexQueryOptions & {
  filename?: string;
  wasm?: IndexWasmInput;
};
export function openUtraceIndex(backend: RangeBackend, options?: OpenIndexOptions): Promise<UtraceIndexClient>;

export class UtraceIndexClient {
  private constructor();
  manifest(options?: IndexQueryOptions): Promise<IndexManifest>;
  frames(options?: IndexQueryOptions): Promise<IndexFrame[]>;
  overview(query?: OverviewQuery, options?: IndexQueryOptions): Promise<IndexOverview>;
  intervals(query?: IntervalQuery, options?: IndexQueryOptions): Promise<IndexIntervals>;
  timerStats(query: TimerStatsQuery, options?: IndexQueryOptions): Promise<IndexTimerStats>;
  instances(query: InstanceQuery, options?: IndexQueryOptions): Promise<IndexInstances>;
  butterfly(query: ScopeQuery, options?: IndexQueryOptions): Promise<IndexButterfly>;
  callTree(query: CallTreeQuery, options?: IndexQueryOptions): Promise<IndexCallTree>;
  bookmarks(query?: RangeQuery, options?: IndexQueryOptions): Promise<IndexBookmarks>;
  logs(query?: RangeQuery, options?: IndexQueryOptions): Promise<IndexLogs>;
  gpuIntervals(query?: GpuIntervalQuery, options?: IndexQueryOptions): Promise<IndexGpuIntervals>;
  gpuFrame(query: GpuFrameQuery, options?: IndexQueryOptions): Promise<IndexGpuFrame>;
  digest(options?: IndexQueryOptions): Promise<JsonObject | null>;
  dashboard(options?: IndexQueryOptions): Promise<JsonObject | null>;
  inventory(options?: IndexQueryOptions): Promise<JsonObject | null>;
  io(): RangeIo;
  release(): void;
}
