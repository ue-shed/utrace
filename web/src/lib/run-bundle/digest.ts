/**
 * Typed model of `uasset utrace digest` output (schema `utrace-digest`).
 *
 * The shapes mirror `src/utrace_digest/model.rs`; `docs/utrace-digest.md` is
 * the contract. This module only reads and validates one digest; it has no
 * view or route dependencies, so comparing two digests can build on it.
 */
import { expectArray, expectNumber, expectObject, expectString, FormatError } from "./validate";

export const DIGEST_SCHEMA = "utrace-digest";
/** Version 2 added `findings`, `workers.all_workers` and the
 * `complete_above_threshold` row evidence; this reader accepts both. */
export const SUPPORTED_DIGEST_VERSIONS = [1, 2] as const;

export type FrameStats = {
  count: number;
  mean_ms: number;
  min_ms: number;
  p50_ms: number;
  p95_ms: number;
  p99_ms: number;
  max_ms: number;
};

export type RangeBound =
  | { source: "explicit_cycle"; cycle: number }
  | { source: "bookmark"; query: string; message: string; cycle: number }
  | { source: "first_game_frame_begin"; cycle: number }
  | { source: "last_game_frame_end"; cycle: number }
  | { source: "cpu_event_extent"; cycle: number }
  /** A bound kind added after this reader was written. */
  | { source: string; cycle: number };

export type AnalysisRange = {
  start_cycle: number;
  end_cycle: number;
  duration_ms: number;
  start: RangeBound;
  end: RangeBound;
};

export type SessionInfo = {
  platform: string;
  app_name: string;
  project_name: string;
  command_line: string;
  branch: string;
  build_version: string;
  changelist: number;
  configuration: string;
  target_type: string;
  instance_id?: string;
};

export type CaptureInfo = {
  source_bytes: number;
  source_fingerprint: string;
  protocol: number;
  cycle_frequency: number;
  start_cycle?: number;
  start_date_time?: number;
  cpu_first_cycle?: number;
  cpu_last_cycle?: number;
  completed_game_frames: number;
  session?: SessionInfo;
};

export type FrameTable = {
  count: number;
  begin_cycle: number[];
  duration_ms: number[];
  gpu_submitted_work_ms: number[];
  stats?: FrameStats;
};

export type Regime = {
  index: number;
  first_frame: number;
  frame_count: number;
  start_cycle: number;
  end_cycle: number;
  duration_ms: number;
  frame_time: FrameStats;
  jitter: number;
  variability: "steady" | "variable" | string;
  gpu_submitted_work_ms_per_frame: number;
};

export type RegimeSection = {
  method: string;
  max_regimes: number;
  capped: boolean;
  regimes: Regime[];
};

export type WindowReason =
  | {
      kind: "regime_representative";
      regime: number;
      frame: number;
      frame_ms: number;
      regime_median_ms: number;
    }
  | { kind: "worst_frame"; frame: number; frame_ms: number }
  | { kind: "near_p95"; frame: number; frame_ms: number; p95_ms: number };

export type SelectedWindow = {
  start_cycle: number;
  end_cycle: number;
  window: string;
  duration_ms: number;
  frames: number[];
  includes_following_frame: boolean;
  /** Unknown reason kinds from newer writers are kept as `{ kind }` only. */
  reasons: (WindowReason | { kind: string })[];
};

export type ThreadRole = "game" | "render" | "rhi" | "worker" | "other";

export type RowEvidence =
  | { grade: "exact" }
  | { grade: "bounded_top_n"; emitted: number; total: number }
  | {
      grade: "complete_above_threshold";
      min_share: number;
      min_ms: number;
      emitted: number;
      total: number;
    }
  | { grade: string };

export type TimerRow = {
  name: string;
  calls: number;
  incl_ms: number;
  self_ms: number;
  calls_per_frame?: number;
  incl_ms_per_frame?: number;
  self_ms_per_frame?: number;
};

export type TimerRemainder = {
  rows: number;
  calls: number;
  self_ms: number;
  self_ms_per_frame?: number;
};

export type TimerTable = {
  frames: number;
  calls: number;
  traced_ms: number;
  busy_ms: number;
  waiting_ms: number;
  looking_for_work_ms: number;
  evidence: RowEvidence;
  rows: TimerRow[];
  remainder?: TimerRemainder;
};

export type ThreadTimers = {
  thread: string;
  role: ThreadRole | string;
  name_source: "thread_info" | "capture_local_id" | string;
  range: TimerTable;
  /** Empty when the range holds fewer than two regimes. */
  regimes: TimerTable[];
};

export type CallTreeNode = {
  parent?: number;
  depth: number;
  kind: "scope" | "depth_limit" | string;
  name: string;
  calls: number;
  incl_ms: number;
  self_ms: number;
  pruned_children_ms: number;
  incl_ms_per_frame?: number;
  self_ms_per_frame?: number;
};

export type TreeEvidence =
  | { grade: "pruned_by_share" }
  | { grade: "truncated_lower_bound"; emitted_node_cap: number }
  | { grade: string };

export type CallTree = {
  thread: string;
  role: ThreadRole | string;
  regime: number;
  frames: number;
  traced_ms: number;
  min_share: number;
  depth_limit: number;
  aggregated_nodes: number;
  evidence: TreeEvidence;
  nodes: CallTreeNode[];
};

export type NamedTime = { name: string; self_ms: number; cores: number };

export type WorkerUtilisation = {
  duration_ms: number;
  busy_ms: number;
  busy_cores: number;
  waiting_ms: number;
  waiting_cores: number;
  looking_for_work_ms: number;
  looking_for_work_cores: number;
  top_busy_scopes: NamedTime[];
  top_waiting_scopes: NamedTime[];
};

/** Rows summed over every worker thread (schema version 2). */
export type WorkerRows = {
  thread: string;
  range: TimerTable;
  /** Empty when the range holds fewer than two regimes. */
  regimes: TimerTable[];
};

export type WorkerSection = {
  waiting_rule: string;
  looking_for_work_rule: string;
  worker_threads: string[];
  all_workers?: WorkerRows;
  range: WorkerUtilisation;
  regimes: WorkerUtilisation[];
};

export type LogPointCount = {
  category: string;
  verbosity: string;
  format: string;
  count: number;
};

export type AnnotationSection = {
  bookmarks: {
    in_range: number;
    truncated: boolean;
    bookmarks: { cycle: number; message: string }[];
  };
  logs: {
    in_range: number;
    evidence: RowEvidence;
    log_points: LogPointCount[];
    remainder?: { log_points: number; count: number };
  };
};

export type DecodeEvidence = Record<string, number>;

/**
 * One candidate problem (schema version 2). Kind-specific fields sit beside
 * the common ones; `docs/utrace-digest.md` lists every kind and threshold.
 */
export type Finding = {
  kind: string;
  severity: "high" | "medium" | "low" | string;
  score_ms: number;
  statement: string;
  look: {
    thread?: string;
    scopes?: string[];
    regime?: number;
    start_cycle: number;
    end_cycle: number;
    window: string;
  };
  thresholds: { name: string; test: string; limit: number; observed: number }[];
  falsified_by: string;
  [field: string]: unknown;
};

export type FindingSection = { findings: Finding[] };

export type TraceDigest = {
  schema: typeof DIGEST_SCHEMA;
  schema_version: number;
  capture: CaptureInfo;
  range: AnalysisRange;
  frames: FrameTable;
  regimes: RegimeSection;
  /** Empty for version 1 digests, which predate findings. */
  findings: FindingSection;
  windows: SelectedWindow[];
  threads: ThreadTimers[];
  call_trees: CallTree[];
  workers: WorkerSection;
  annotations: AnnotationSection;
  decode: DecodeEvidence;
};

/**
 * Validate the parts every reader relies on and fill optional arrays.
 * Unknown fields are kept; unknown enum values are tolerated because the Rust
 * enums are `#[non_exhaustive]`.
 */
export function parseDigest(value: unknown): TraceDigest {
  const root = expectObject(value, "digest");
  const schema = expectString(root.schema, "digest.schema");
  if (schema !== DIGEST_SCHEMA) {
    throw new FormatError(
      "schema",
      `Expected a ${DIGEST_SCHEMA} document but found schema "${schema}".`,
    );
  }
  const version = expectNumber(root.schema_version, "digest.schema_version");
  if (!(SUPPORTED_DIGEST_VERSIONS as readonly number[]).includes(version)) {
    throw new FormatError(
      "version",
      `Digest schema version ${version} is not supported by this viewer (supported: ${SUPPORTED_DIGEST_VERSIONS.join(", ")}).`,
    );
  }
  const capture = expectObject(root.capture, "digest.capture");
  expectNumber(capture.cycle_frequency, "digest.capture.cycle_frequency");
  expectString(capture.source_fingerprint, "digest.capture.source_fingerprint");
  const range = expectObject(root.range, "digest.range");
  expectNumber(range.start_cycle, "digest.range.start_cycle");
  expectNumber(range.end_cycle, "digest.range.end_cycle");
  const frames = expectObject(root.frames, "digest.frames");
  const begins = expectArray(frames.begin_cycle, "digest.frames.begin_cycle");
  const durations = expectArray(frames.duration_ms, "digest.frames.duration_ms");
  if (begins.length !== durations.length) {
    throw new FormatError(
      "parse",
      "digest.frames.begin_cycle and duration_ms have different lengths.",
    );
  }
  if (!Array.isArray(frames.gpu_submitted_work_ms)) frames.gpu_submitted_work_ms = [];
  const regimes = expectObject(root.regimes, "digest.regimes");
  expectArray(regimes.regimes, "digest.regimes.regimes");
  expectArray(root.windows, "digest.windows");
  const threads = expectArray(root.threads, "digest.threads");
  for (const [index, thread] of threads.entries()) {
    const entry = expectObject(thread, `digest.threads[${index}]`);
    expectObject(entry.range, `digest.threads[${index}].range`);
    if (!Array.isArray(entry.regimes)) entry.regimes = [];
  }
  expectArray(root.call_trees, "digest.call_trees");
  const workers = expectObject(root.workers, "digest.workers");
  if (workers.all_workers != null) {
    const allWorkers = expectObject(workers.all_workers, "digest.workers.all_workers");
    expectObject(allWorkers.range, "digest.workers.all_workers.range");
    if (!Array.isArray(allWorkers.regimes)) allWorkers.regimes = [];
  }
  if (root.findings == null) root.findings = { findings: [] };
  expectArray(expectObject(root.findings, "digest.findings").findings, "digest.findings.findings");
  expectObject(root.annotations, "digest.annotations");
  if (root.decode == null) root.decode = {};
  return root as unknown as TraceDigest;
}

/** Regime index for every frame in the digest's frame table. */
export function regimeOfFrame(digest: TraceDigest): Int32Array {
  const result = new Int32Array(digest.frames.count).fill(-1);
  for (const regime of digest.regimes.regimes) {
    result.fill(
      regime.index,
      regime.first_frame,
      Math.min(result.length, regime.first_frame + regime.frame_count),
    );
  }
  return result;
}

export function cyclesToMs(cycles: number, frequency: number): number {
  return frequency > 0 ? (cycles * 1000) / frequency : Number.NaN;
}
