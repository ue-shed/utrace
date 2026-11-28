/**
 * Pure view logic for the run view: labels, table rows, tree flattening and
 * window bookkeeping. Kept free of Solid so it is unit-tested directly.
 */
import type {
  CallTree,
  RowEvidence,
  SelectedWindow,
  ThreadTimers,
  TimerTable,
  TraceDigest,
  WindowReason,
} from "./digest";

// ---- Windows --------------------------------------------------------------

export type WindowView = {
  index: number;
  /** "W1", "W2", … in time order. */
  label: string;
  startCycle: number;
  endCycle: number;
  durationMs: number;
  /** The most telling reason first: worst, then p95, then regime. */
  headline: string;
  reasons: string[];
  kinds: string[];
  includesFollowingFrame: boolean;
  frames: number[];
};

const REASON_ORDER = ["worst_frame", "near_p95", "regime_representative"];

function ms(value: number, digits = 2): string {
  return `${value.toFixed(digits)} ms`;
}

export function describeReason(reason: WindowReason | { kind: string }): string {
  switch (reason.kind) {
    case "worst_frame": {
      const r = reason as Extract<WindowReason, { kind: "worst_frame" }>;
      return `Worst frame in range: frame ${r.frame + 1} took ${ms(r.frame_ms)}`;
    }
    case "near_p95": {
      const r = reason as Extract<WindowReason, { kind: "near_p95" }>;
      return `Near the 95th percentile: frame ${r.frame + 1} took ${ms(r.frame_ms)} (p95 ${ms(r.p95_ms)})`;
    }
    case "regime_representative": {
      const r = reason as Extract<WindowReason, { kind: "regime_representative" }>;
      return `Typical frame of regime ${r.regime + 1}: frame ${r.frame + 1} took ${ms(r.frame_ms)} (regime median ${ms(r.regime_median_ms)})`;
    }
    default:
      return `Selected by the digest (${reason.kind.replace(/_/g, " ")})`;
  }
}

export function shortReason(reason: WindowReason | { kind: string }): string {
  switch (reason.kind) {
    case "worst_frame":
      return `Worst frame · ${ms((reason as { frame_ms: number }).frame_ms, 1)}`;
    case "near_p95":
      return `Near p95 · ${ms((reason as { frame_ms: number }).frame_ms, 1)}`;
    case "regime_representative":
      return `Regime ${(reason as { regime: number }).regime + 1} typical · ${ms((reason as { frame_ms: number }).frame_ms, 1)}`;
    default:
      return reason.kind.replace(/_/g, " ");
  }
}

export function windowViews(windows: readonly SelectedWindow[]): WindowView[] {
  return [...windows]
    .sort((a, b) => a.start_cycle - b.start_cycle)
    .map((window, index) => {
      const reasons = [...window.reasons].sort(
        (a, b) => rank(a.kind) - rank(b.kind),
      );
      return {
        index,
        label: `W${index + 1}`,
        startCycle: window.start_cycle,
        endCycle: window.end_cycle,
        durationMs: window.duration_ms,
        headline: reasons.length ? shortReason(reasons[0]) : "Selected window",
        reasons: reasons.map(describeReason),
        kinds: reasons.map((reason) => reason.kind),
        includesFollowingFrame: window.includes_following_frame,
        frames: window.frames,
      };
    });
}

function rank(kind: string): number {
  const index = REASON_ORDER.indexOf(kind);
  return index < 0 ? REASON_ORDER.length : index;
}

/** The window that contains `cycle`, if any. Windows are sorted and disjoint. */
export function windowAt(windows: readonly WindowView[], cycle: number): WindowView | undefined {
  return windows.find((window) => cycle >= window.startCycle && cycle < window.endCycle);
}

/** The window holding most of `[start, end)`, or the nearest one. */
export function windowForRange(
  windows: readonly WindowView[],
  start: number,
  end: number,
): WindowView | undefined {
  let best: WindowView | undefined;
  let bestOverlap = 0;
  for (const window of windows) {
    const overlap = Math.min(end, window.endCycle) - Math.max(start, window.startCycle);
    if (overlap > bestOverlap) {
      best = window;
      bestOverlap = overlap;
    }
  }
  return best;
}

/**
 * Limits a requested range to one kept window, because time between windows
 * was not kept: querying across a gap would draw it as idle time.
 */
export function clampToWindow(
  windows: readonly WindowView[],
  start: number,
  end: number,
): { startCycle: number; endCycle: number; window: WindowView; clamped: boolean } | undefined {
  const window = windowForRange(windows, start, end) ?? nearestWindow(windows, start);
  if (!window) return undefined;
  const startCycle = Math.max(start, window.startCycle);
  const endCycle = Math.min(end, window.endCycle);
  if (startCycle >= endCycle) {
    return { startCycle: window.startCycle, endCycle: window.endCycle, window, clamped: true };
  }
  return { startCycle, endCycle, window, clamped: startCycle !== start || endCycle !== end };
}

function nearestWindow(windows: readonly WindowView[], cycle: number): WindowView | undefined {
  let best: WindowView | undefined;
  let bestDistance = Number.POSITIVE_INFINITY;
  for (const window of windows) {
    const distance =
      cycle < window.startCycle
        ? window.startCycle - cycle
        : cycle >= window.endCycle
          ? cycle - window.endCycle
          : 0;
    if (distance < bestDistance) {
      best = window;
      bestDistance = distance;
    }
  }
  return best;
}

/** Frames fully inside some window; edge frames that only touch a window are dropped. */
export function framesInsideWindows<T extends { begin_cycle: number; end_cycle: number }>(
  frames: readonly T[],
  windows: readonly WindowView[],
): { inside: T[]; edge: number } {
  const inside: T[] = [];
  let edge = 0;
  for (const frame of frames) {
    const window = windowAt(windows, frame.begin_cycle);
    if (window && frame.end_cycle <= window.endCycle) inside.push(frame);
    else edge += 1;
  }
  return { inside, edge };
}

// ---- Timer tables ---------------------------------------------------------

export type TimerScope = { kind: "range" } | { kind: "regime"; index: number };
export type TimerMode = "per_frame" | "total";

export type TimerRowView = {
  name: string;
  calls: number;
  inclMs: number;
  selfMs: number;
  /** Share of the thread's traced time spent in this scope's self time. */
  selfShare: number;
};

export type TimerTableView = {
  rows: TimerRowView[];
  remainder?: { rows: number; calls: number; selfMs: number; selfShare: number };
  frames: number;
  tracedMs: number;
  busyMs: number;
  waitingMs: number;
  lookingForWorkMs: number;
  callsTotal: number;
  evidence: string;
  exact: boolean;
  /** Per-frame values were requested but the table has no frames. */
  perFrameUnavailable: boolean;
};

export function timerTable(thread: ThreadTimers, scope: TimerScope): TimerTable | undefined {
  return scope.kind === "range" ? thread.range : thread.regimes[scope.index];
}

export function evidenceLabel(evidence: RowEvidence): { text: string; exact: boolean } {
  if (evidence.grade === "exact") return { text: "Exact: every scope is listed", exact: true };
  if (evidence.grade === "bounded_top_n") {
    const bounded = evidence as Extract<RowEvidence, { grade: "bounded_top_n" }>;
    return {
      text: `Top ${bounded.emitted} of ${bounded.total} scopes; the rest are summed in the remainder row. A scope missing here may simply be small.`,
      exact: false,
    };
  }
  if (evidence.grade === "complete_above_threshold") {
    const complete = evidence as Extract<RowEvidence, { grade: "complete_above_threshold" }>;
    return {
      text: `Every scope with at least ${complete.min_ms} ms of self or inclusive time (${complete.emitted} of ${complete.total}); the rest are summed in the remainder row.`,
      exact: false,
    };
  }
  return { text: `Evidence: ${evidence.grade.replace(/_/g, " ")}`, exact: false };
}

export function timerTableView(table: TimerTable, mode: TimerMode): TimerTableView {
  const perFrame = mode === "per_frame";
  const frames = table.frames;
  const perFrameUnavailable = perFrame && frames === 0;
  const scale = (total: number, provided: number | undefined) =>
    !perFrame ? total : (provided ?? (frames > 0 ? total / frames : Number.NaN));
  const traced = table.traced_ms;
  const evidence = evidenceLabel(table.evidence);
  return {
    rows: table.rows.map((row) => ({
      name: row.name,
      calls: scale(row.calls, row.calls_per_frame),
      inclMs: scale(row.incl_ms, row.incl_ms_per_frame),
      selfMs: scale(row.self_ms, row.self_ms_per_frame),
      selfShare: traced > 0 ? row.self_ms / traced : 0,
    })),
    remainder: table.remainder && {
      rows: table.remainder.rows,
      calls: scale(table.remainder.calls, undefined),
      selfMs: scale(table.remainder.self_ms, table.remainder.self_ms_per_frame),
      selfShare: traced > 0 ? table.remainder.self_ms / traced : 0,
    },
    frames,
    tracedMs: scale(traced, undefined),
    busyMs: scale(table.busy_ms, undefined),
    waitingMs: scale(table.waiting_ms, undefined),
    lookingForWorkMs: scale(table.looking_for_work_ms, undefined),
    callsTotal: scale(table.calls, undefined),
    evidence: evidence.text,
    exact: evidence.exact,
    perFrameUnavailable,
  };
}

const ROLE_ORDER = ["game", "render", "rhi", "worker", "other"];

/** Game, render, RHI first, then workers and others by traced time. */
export function orderedThreads(threads: readonly ThreadTimers[]): ThreadTimers[] {
  return [...threads].sort((a, b) => {
    const role = roleRank(a.role) - roleRank(b.role);
    if (role !== 0) return role;
    if (roleRank(a.role) < 3) return 0;
    return b.range.traced_ms - a.range.traced_ms;
  });
}

function roleRank(role: string): number {
  const index = ROLE_ORDER.indexOf(role);
  return index < 0 ? ROLE_ORDER.length : index;
}

export function matchesSearch(name: string, query: string): boolean {
  const text = query.trim().toLowerCase();
  return text === "" || name.toLowerCase().includes(text);
}

// ---- Call trees -----------------------------------------------------------

export type CallTreeRow = {
  index: number;
  depth: number;
  name: string;
  kind: string;
  calls: number;
  inclMs: number;
  selfMs: number;
  prunedMs: number;
  /** Inclusive share of the thread's traced time. */
  share: number;
  hasChildren: boolean;
  expanded: boolean;
  /** Search hit on this node (ancestors of hits are shown expanded). */
  match: boolean;
  /**
   * A summary row after an expanded node's children: the time of children
   * below the share threshold, in `inclMs`. `index` is the parent's.
   */
  pruned?: true;
};

export function childrenOf(tree: CallTree): number[][] {
  const children = tree.nodes.map(() => [] as number[]);
  tree.nodes.forEach((node, index) => {
    if (node.parent != null && children[node.parent]) children[node.parent].push(index);
  });
  return children;
}

/** Nodes shallower than `depth` start expanded. */
export function defaultExpanded(tree: CallTree, depth = 2): Set<number> {
  const expanded = new Set<number>();
  tree.nodes.forEach((node, index) => {
    if (node.depth < depth) expanded.add(index);
  });
  return expanded;
}

/**
 * Visible rows in depth-first order. With a search, matching nodes and their
 * ancestors are shown regardless of expansion, and everything else hidden.
 */
export function callTreeRows(
  tree: CallTree,
  expanded: ReadonlySet<number>,
  mode: TimerMode,
  query = "",
): CallTreeRow[] {
  const children = childrenOf(tree);
  const text = query.trim().toLowerCase();
  const visibleForSearch = new Set<number>();
  if (text) {
    tree.nodes.forEach((node, index) => {
      if (!node.name.toLowerCase().includes(text)) return;
      let current: number | undefined = index;
      while (current != null && !visibleForSearch.has(current)) {
        visibleForSearch.add(current);
        current = tree.nodes[current].parent;
      }
    });
  }
  const perFrame = mode === "per_frame" && tree.frames > 0;
  const value = (total: number, provided: number | undefined) =>
    perFrame ? (provided ?? total / tree.frames) : total;
  const rows: CallTreeRow[] = [];
  const visit = (index: number) => {
    const node = tree.nodes[index];
    if (text && !visibleForSearch.has(index)) return;
    const open = text ? true : expanded.has(index);
    rows.push({
      index,
      depth: node.depth,
      name: node.name,
      kind: node.kind,
      calls: perFrame ? node.calls / tree.frames : node.calls,
      inclMs: value(node.incl_ms, node.incl_ms_per_frame),
      selfMs: value(node.self_ms, node.self_ms_per_frame),
      prunedMs: perFrame ? node.pruned_children_ms / tree.frames : node.pruned_children_ms,
      share: tree.traced_ms > 0 ? node.incl_ms / tree.traced_ms : 0,
      hasChildren: children[index].length > 0,
      expanded: open,
      match: text !== "" && node.name.toLowerCase().includes(text),
    });
    if (!open) return;
    for (const child of children[index]) visit(child);
    if (!text && node.pruned_children_ms > 0) {
      const pruned = perFrame ? node.pruned_children_ms / tree.frames : node.pruned_children_ms;
      rows.push({
        index,
        depth: node.depth + 1,
        name: "smaller children",
        kind: "pruned",
        calls: Number.NaN,
        inclMs: pruned,
        selfMs: Number.NaN,
        prunedMs: pruned,
        share: tree.traced_ms > 0 ? node.pruned_children_ms / tree.traced_ms : 0,
        hasChildren: false,
        expanded: false,
        match: false,
        pruned: true,
      });
    }
  };
  tree.nodes.forEach((node, index) => {
    if (node.parent == null) visit(index);
  });
  return rows;
}

export function callTreeFor(
  digest: TraceDigest,
  thread: string,
  regime: number,
): CallTree | undefined {
  return digest.call_trees.find((tree) => tree.thread === thread && tree.regime === regime);
}

// ---- Frames ---------------------------------------------------------------

export type FrameSeriesPoint = {
  frame: number;
  /** Seconds from the analysis range start. */
  t: number;
  ms: number;
  gpuMs: number;
  regime: number;
};

export function frameSeries(digest: TraceDigest): FrameSeriesPoint[] {
  const frequency = digest.capture.cycle_frequency;
  const start = digest.range.start_cycle;
  const regimes = digest.regimes.regimes;
  let regime = 0;
  return digest.frames.begin_cycle.map((begin, frame) => {
    while (
      regime + 1 < regimes.length &&
      frame >= regimes[regime + 1].first_frame
    )
      regime += 1;
    return {
      frame,
      t: frequency > 0 ? (begin - start) / frequency : frame,
      ms: digest.frames.duration_ms[frame],
      gpuMs: digest.frames.gpu_submitted_work_ms[frame] ?? 0,
      regime: regimes.length ? regime : -1,
    };
  });
}

/** Seconds from the analysis range start. */
export function secondsFromRangeStart(digest: TraceDigest, cycle: number): number {
  const frequency = digest.capture.cycle_frequency;
  return frequency > 0 ? (cycle - digest.range.start_cycle) / frequency : 0;
}

export function rangeBoundLabel(bound: { source: string; cycle: number; message?: string; query?: string }): string {
  switch (bound.source) {
    case "bookmark":
      return `bookmark “${bound.message ?? bound.query ?? ""}”`;
    case "first_game_frame_begin":
      return "first Game frame";
    case "last_game_frame_end":
      return "last Game frame";
    case "explicit_cycle":
      return `cycle ${bound.cycle}`;
    case "cpu_event_extent":
      return "CPU event extent";
    default:
      return bound.source.replace(/_/g, " ");
  }
}

/** A share of a total as a percentage string. */
export function percent(part: number, whole = 1, digits = 1): string {
  if (!(whole > 0)) return "—";
  return `${((part / whole) * 100).toFixed(digits)}%`;
}

export function formatMs(value: number, digits = 3): string {
  if (!Number.isFinite(value)) return "—";
  return value.toLocaleString("en-US", {
    minimumFractionDigits: 0,
    maximumFractionDigits: digits,
  });
}

/** The longest label that fits `width` px at the 10 px chart font (about 5.6 px a character). */
export function fitLabel(width: number, labels: readonly string[]): string | undefined {
  return labels.find((label) => label.length * 5.6 + 8 <= width);
}
