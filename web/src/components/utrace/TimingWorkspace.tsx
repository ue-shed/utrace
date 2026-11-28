import {
  For,
  Show,
  createEffect,
  createMemo,
  createSignal,
  on,
  onCleanup,
  onMount,
  untrack,
  type JSX,
} from "solid-js";
import {
  TimerStatistics,
  type TimerIdentity,
  type TimerRange,
} from "./TimerStatistics";
import { WorkspaceSplitter } from "./WorkspaceSplitter";
import { markerSelectionBounds } from "../../lib/workspace-range";
import "./workspace.css";
import "./index-workspace.css";
import { DropZone } from "../DropZone";
import { FrameBrowser } from "../FrameBrowser";
import {
  ScopeTimeline,
  type TimelineLaneInterval,
} from "../ScopeTimeline";
import { FrameCostBrushChart, type FrameYMetric } from "../Charts";
import {
  AnnotationsPanel,
  CapturePanel,
  ConcurrencyPanel,
  GpuPanel,
  IoPanel,
  MemoryPanel,
  MetricsPanel,
  OverviewPanel,
} from "./AnalysisPanels";
import { FramePercentileTable } from "./FramePercentileTable";
import {
  analysisWindowFromSelection,
  cyclesToMs,
  frameSelectionForAnalysisSelection,
  type AnalysisSelection,
  type AnalysisWindow,
} from "../../lib/analysis-range";
import type { FrameSelection } from "../../lib/frame-selection";
import { triageFrameMarkers } from "../../lib/frame-marker-triage";
import {
  filterFramesByType,
  type TraceFrameTypeFilter,
} from "../../lib/frame-type";
import { createLatestValuePublisher } from "../../lib/latest-value-publisher";
import {
  liveFrameFromPatch,
  mergeLiveFrameTiming,
} from "../../lib/live-frame-timing";
import {
  buildFrameDisplayMap,
  formatCaptureElapsed,
  formatFrameLabel,
  type FrameLabelMode,
} from "../../lib/frame-display";
import {
  ParseRequestError,
  RETAIN_ALL_UTRACE_FRAMES,
  formatParseTiming,
  type ParseTiming,
} from "../../lib/api";
import { UTRACE_SPAN } from "../../lib/perf-span-types";
import {
  afterNextPaint,
  beginUtraceSpan,
  endUtraceSpan,
  resetUtraceTelemetry,
} from "../../lib/perf-spans";
import {
  cancelWasmParsing,
  parseUtraceProgressWithWasm,
  prepareUtraceWasm,
  releaseUtraceSessionWithWasm,
} from "../../lib/wasm-worker-client";
import {
  indexProvider,
  sessionProvider,
  type TimingDataProvider,
} from "../../lib/timing-data";
import { isAbort, type IndexHandle } from "../../lib/utrace-index/client";
import { formatMiB, type RangeIo } from "../../lib/utrace-index/range-source";
import { ScopeInspector, type ScopeTarget } from "./ScopeInspector";
import { formatNumber } from "../../lib/format";
import {
  clampToWindow,
  framesInsideWindows,
  windowForRange,
  type WindowView,
} from "../../lib/run-bundle/view";
import { SliceWindowStrip } from "./run/SliceWindowStrip";
import type {
  CorrelatedFrameSummary,
  FrameTimingSummary,
  GpuTimelineDashboard,
  UtraceDashboard,
  UtraceInventory,
  UtraceTimelineQuery,
  UtraceProgressEvent,
} from "../../lib/types";

type WorkbenchTab =
  | "scope"
  | "overview"
  | "frames"
  | "cpu"
  | "gpu"
  | "metrics"
  | "memory"
  | "io"
  | "concurrency"
  | "annotations"
  | "capture";

const MAX_LIVE_CHART_FRAMES = Number.MAX_SAFE_INTEGER;
/** Intervals one timeline query returns: the longest visible ones. */
const TIMELINE_LIMIT = 2500;
const LIVE_FRAME_RENDER_POINT_BUDGET = 600;

function progressTotal(
  event: UtraceProgressEvent | null,
  fallback: number,
): number {
  return event && event.type !== "failed"
    ? (event.progress.total_bytes ?? fallback)
    : fallback;
}

function progressPhase(event: UtraceProgressEvent | null): string {
  if (!event) return "Preparing capture";
  if (event.type === "failed") return "Parsing failed";
  if (event.progress.phase === "reading") return "Reading capture";
  if (event.progress.phase === "analyzing")
    return "Building analysis and CPU index";
  return "Analysis complete";
}

function progressPercent(
  event: UtraceProgressEvent | null,
  fallback: number,
): string {
  if (!event || event.type === "failed") return "Preparing capture";
  if (event.progress.phase === "analyzing") return "Finalizing analysis";
  const total = progressTotal(event, fallback);
  return total > 0
    ? `${Math.min(100, Math.round((event.progress.bytes_consumed / total) * 100))}%`
    : "Reading";
}

/** What the workspace needs to present a run-bundle slice honestly. */
export type WorkspaceSlice = {
  windows: WindowView[];
  /** Total kept time and the analysis range it was cut from. */
  keptMs: number;
  rangeMs: number;
  sourceName: string;
};

/** A `.utidx` index: tracks and timers come from byte-range reads of it. */
export type WorkspaceIndex = {
  handle: IndexHandle;
  /** Every frame from the index frame table. */
  frames: FrameTimingSummary[];
  /** The cycle "0 s" means, as in the run overview (its analysis range start). */
  originCycle?: number;
};

/** Open this range, optionally with scopes to point at (a digest finding). */
export type WorkspaceFocus = {
  startCycle: number;
  endCycle: number;
  /** Exact scope names; the first is selected and inspected. */
  scopes?: string[];
  /** What the range is, shown above the tracks. */
  label?: string;
  nonce: number;
};

export type TimingWorkspaceProps = {
  /** Opened as soon as it is set; the welcome drop zone is not shown. */
  source?: File;
  /** Read tracks and timers from an index instead of parsing a capture. */
  index?: WorkspaceIndex;
  /** Jump to this range; bump `nonce` to jump to the same range again. */
  focusRange?: WorkspaceFocus;
  /** Present when `source` is a slice: windows replace the full-capture view. */
  slice?: WorkspaceSlice;
  /** Jump to this window; bump `nonce` to jump to the same window again. */
  focusWindow?: { index: number; nonce: number };
  title?: string;
  eyebrow?: string;
  headerActions?: JSX.Element;
};

export function TimingWorkspace(props: TimingWorkspaceProps) {
  onMount(() => {
    // An index workspace never parses; it loads the smaller index module.
    if (!props.index) void prepareUtraceWasm();
  });
  const [busy, setBusy] = createSignal(false);
  const [timelineBusy, setTimelineBusy] = createSignal(false);
  const [gpuBusy, setGpuBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [file, setFile] = createSignal<File | null>(null);
  const [fileName, setFileName] = createSignal<string | null>(null);
  const [dashboard, setDashboard] = createSignal<UtraceDashboard | null>(null);
  const [inventory, setInventory] = createSignal<UtraceInventory | null>(null);
  const [selectedFrame, setSelectedFrame] = createSignal<number | null>(null);
  const [selectedMarker, setSelectedMarker] =
    createSignal<FrameTimingSummary | null>(null);
  const [timelineDetail, setTimelineDetail] =
    createSignal<UtraceTimelineQuery | null>(null);
  const [timelineSessionId, setTimelineSessionId] = createSignal<string>();
  /** Answers range queries: the index when there is one, else the session. */
  const provider = createMemo((): TimingDataProvider | undefined => {
    if (props.index) return indexProvider(props.index.handle);
    const sessionId = timelineSessionId();
    return sessionId ? sessionProvider(sessionId) : undefined;
  });
  const [indexIo, setIndexIo] = createSignal<RangeIo>();
  const [dashboardLoading, setDashboardLoading] = createSignal(false);
  const [focusLabel, setFocusLabel] = createSignal<string>();
  const [scopeTarget, setScopeTarget] = createSignal<ScopeTarget | null>(null);
  const [viewportDetail, setViewportDetail] = createSignal<{
    domain: [number, number];
    intervals: UtraceTimelineQuery["timeline"]["intervals"];
    returned: number;
    total: number;
  } | null>(null);
  const [viewportBusy, setViewportBusy] = createSignal(false);
  const [gpuTimeline, setGpuTimeline] =
    createSignal<GpuTimelineDashboard | null>(null);
  const [rangeStart, setRangeStart] = createSignal("");
  const [rangeEnd, setRangeEnd] = createSignal("");
  const [threadFilter, setThreadFilter] = createSignal("");
  const [scopeSearch, setScopeSearch] = createSignal("");
  const [tab, setTab] = createSignal<WorkbenchTab>("cpu");
  const [timingHeight, setTimingHeight] = createSignal(320);
  const [timerRange, setTimerRange] = createSignal<TimerRange | null>(null);
  const [focusedTimer, setFocusedTimer] = createSignal<TimerIdentity | null>(
    null,
  );
  const [draftSelection, setDraftSelection] = createSignal<
    FrameSelection | null | undefined
  >();
  const [analysisSelection, setAnalysisSelection] =
    createSignal<AnalysisSelection | null>(null);
  const [frameMetric, setFrameMetric] = createSignal<FrameYMetric>("frame_ms");
  const [frameTypeFilter, setFrameTypeFilter] =
    createSignal<TraceFrameTypeFilter>("game");
  const [frameLabelMode] = createSignal<FrameLabelMode>("relative");
  const [targetFps, setTargetFps] = createSignal(60);
  const [loadTiming, setLoadTiming] = createSignal<{
    dashboard?: ParseTiming;
    inventory?: ParseTiming;
    wall_ms: number;
  } | null>(null);
  const [decodeProgress, setDecodeProgress] =
    createSignal<UtraceProgressEvent | null>(null);
  const [liveFrameTiming, setLiveFrameTiming] = createSignal<
    FrameTimingSummary[]
  >([]);
  const [streamedBootstrap, setStreamedBootstrap] =
    createSignal<
      Extract<UtraceProgressEvent, { type: "bootstrap" }>["bootstrap"]
    >();
  const [liveRevision, setLiveRevision] = createSignal(0);
  let lastLiveQuery = 0;
  let initialRangeShown = false;
  let latestLiveFrameTiming: FrameTimingSummary[] = [];
  const liveFramePublisher = createLatestValuePublisher({
    publish: setLiveFrameTiming,
  });
  const updateLiveFrames = (event: UtraceProgressEvent) => {
    if (event.type !== "snapshot" || event.patch.type !== "frames") return;
    latestLiveFrameTiming = mergeLiveFrameTiming(
      latestLiveFrameTiming,
      event.patch.frames.map(liveFrameFromPatch),
      MAX_LIVE_CHART_FRAMES,
    );
    liveFramePublisher.publishLatest(latestLiveFrameTiming);
  };
  let loadAbort: AbortController | null = null;
  let timelineRequest = 0;
  let gpuRequest = 0;
  let timelineAbort: AbortController | null = null;
  let viewportAbort: AbortController | null = null;
  /** Scope to select once the focused range's tracks arrive. */
  let pendingFocus: { names?: string[]; specId?: number } | undefined;

  const cancelActiveLoad = ({ flushLiveFrames = false } = {}) => {
    if (flushLiveFrames) liveFramePublisher.flush();
    else liveFramePublisher.cancel();
    loadAbort?.abort();
  };

  const invalidateDetailRequests = () => {
    timelineRequest += 1;
    gpuRequest += 1;
    timelineAbort?.abort();
    timelineAbort = null;
    viewportAbort?.abort();
    viewportAbort = null;
    setViewportDetail(null);
    setViewportBusy(false);
    setTimelineBusy(false);
    setGpuBusy(false);
  };

  const resetLiveFrames = () => {
    liveFramePublisher.cancel();
    latestLiveFrameTiming = [];
    setLiveFrameTiming([]);
  };

  onCleanup(() => {
    cancelActiveLoad();
    invalidateDetailRequests();
    // An index workspace parsed nothing; the Worker keeps serving the index.
    if (!props.index) cancelWasmParsing();
  });

  const dash = createMemo(() => dashboard()?.dashboard ?? null);
  const cycleFrequency = () =>
    props.index?.handle.manifest.cycle_frequency ??
    dash()?.prologue?.cycle_frequency ??
    streamedBootstrap()?.prologue?.cycle_frequency;
  const frames = createMemo(() => dash()?.frame_correlation.frames ?? []);
  const typedFrames = createMemo((): FrameTimingSummary[] => {
    // The index frame table holds every frame; a dashboard may cap them.
    const completed = props.index?.frames ?? dash()?.frame_timing?.frames;
    const all = completed ?? liveFrameTiming();
    return filterFramesByType(all, frameTypeFilter());
  });
  // A slice also holds the frames that only touch a window edge; their work
  // was not kept, so they would read as cheap frames. Show whole frames only.
  const slicedFrames = createMemo(() => {
    const windows = props.slice?.windows;
    return windows ? framesInsideWindows(typedFrames(), windows) : undefined;
  });
  const chartFrames = createMemo(
    (): FrameTimingSummary[] => slicedFrames()?.inside ?? typedFrames(),
  );
  const navigatorSegments = createMemo(() =>
    props.slice?.windows.map((window) => ({
      start: window.startCycle,
      end: window.endCycle,
      label: `${window.label} · ${window.headline}`,
    })),
  );
  const [sliceNotice, setSliceNotice] = createSignal<string | null>(null);
  /** In a slice, a range never spans the discarded time between windows. */
  const limitToSlice = (startCycle: number, endCycle: number) => {
    const windows = props.slice?.windows;
    if (!windows?.length) return { startCycle, endCycle };
    const limited = clampToWindow(windows, startCycle, endCycle);
    if (!limited) return { startCycle, endCycle };
    setSliceNotice(
      limited.clamped
        ? `Selection limited to ${limited.window.label}: time between windows was not kept.`
        : null,
    );
    return { startCycle: limited.startCycle, endCycle: limited.endCycle };
  };
  const frameDisplays = createMemo(() =>
    buildFrameDisplayMap({
      frames: frames(),
      cycleFrequency: cycleFrequency(),
    }),
  );
  const presentFrame = (frame: CorrelatedFrameSummary) => {
    const display = frameDisplays().get(frame.frame_number);
    return {
      label: `#${formatFrameLabel({
        frameNumber: frame.frame_number,
        display,
        mode: frameLabelMode(),
      })}`,
      elapsedSeconds: display?.elapsedSeconds,
      elapsedLabel: formatCaptureElapsed(display?.elapsedSeconds),
    };
  };
  const frameCaption = (frameNumber: number) => {
    const display = frameDisplays().get(frameNumber);
    const label = `#${formatFrameLabel({
      frameNumber,
      display,
      mode: frameLabelMode(),
    })}`;
    const time = formatCaptureElapsed(display?.elapsedSeconds);
    return time === "—" ? label : `${label} · ${time}`;
  };
  const markerCaption = (frame: FrameTimingSummary) => {
    const firstCycle = chartFrames()[0]?.begin_cycle;
    const frequency = cycleFrequency();
    const elapsed =
      firstCycle != null && frequency != null && frequency > 0
        ? (frame.begin_cycle - firstCycle) / frequency
        : undefined;
    const time = formatCaptureElapsed(elapsed);
    const label = `Marker #${frame.frame_number}`;
    return time === "—" ? label : `${label} · ${time}`;
  };
  const analysisWindow = createMemo((): AnalysisWindow =>
    analysisWindowFromSelection(frames(), analysisSelection()),
  );
  const chartSelection = createMemo((): FrameSelection | null =>
    draftSelection() !== undefined
      ? draftSelection()!
      : frameSelectionForAnalysisSelection(chartFrames(), analysisSelection()),
  );
  const visibleFrames = createMemo(() => analysisWindow().frames);
  const framesInSelection = createMemo(() => {
    const selected = analysisSelection();
    if (selected?.kind !== "cycles") return 0;
    return chartFrames().filter(
      (frame) =>
        frame.begin_cycle < selected.endCycle &&
        frame.end_cycle > selected.startCycle,
    ).length;
  });
  const analysisWindowDuration = createMemo(() => {
    const selected = analysisSelection();
    const window = selected?.kind === "cycles" ? selected : analysisWindow();
    if (window.startCycle == null || window.endCycle == null) return null;
    const durationCycles = Math.max(0, window.endCycle - window.startCycle);
    const milliseconds = cyclesToMs(durationCycles, cycleFrequency());
    return milliseconds == null
      ? `${formatNumber(durationCycles, 0)} cycles`
      : `${formatNumber(milliseconds, 2)} ms`;
  });
  const frameBudgetMs = createMemo(() => 1000 / targetFps());
  const triage = createMemo(() =>
    triageFrameMarkers({
      frames: chartFrames(),
      cycleFrequency: cycleFrequency(),
      budgetMs: frameBudgetMs(),
    }),
  );

  const threadNames = createMemo(() => {
    const map = new Map<number, string>();
    for (const thread of props.index?.handle.manifest.threads ?? []) {
      if (thread.name) map.set(thread.thread_id, thread.name);
    }
    for (const thread of dash()?.cpu.threads ?? []) {
      if (thread.name || !map.has(thread.thread_id)) {
        map.set(thread.thread_id, thread.name ?? `thread ${thread.thread_id}`);
      }
    }
    for (const info of dash()?.thread_info ??
      streamedBootstrap()?.thread_info ??
      []) {
      if (info.name && !map.has(info.thread_id)) {
        map.set(info.thread_id, info.name);
      }
    }
    return map;
  });

  const threadOptions = createMemo(() =>
    [...threadNames().entries()]
      .map(([id, name]) => ({ id, name }))
      .sort((a, b) => a.name.localeCompare(b.name)),
  );

  const cpuTimelineIntervals = createMemo((): TimelineLaneInterval[] => {
    const timeline = timelineDetail()?.timeline;
    if (!timeline) return [];
    const names = threadNames();
    // A zoomed viewport's own query adds the shorter spans it can now show.
    const detail = viewportDetail()?.intervals;
    let intervals = timeline.intervals;
    if (detail?.length) {
      const seen = new Set(intervals.map(intervalKey));
      intervals = intervals.concat(detail.filter((interval) => !seen.has(intervalKey(interval))));
    }
    return intervals.map((interval) => ({
      id: `cpu-${interval.thread_id}-${interval.start_cycle}-${interval.spec_id}-${interval.metadata_id ?? ""}`,
      lane: names.get(interval.thread_id) || `thread ${interval.thread_id}`,
      label: interval.rendered_name ?? interval.name,
      sourceLabel: interval.name,
      start: interval.start_cycle,
      end: interval.end_cycle,
      threadId: interval.thread_id,
      specId: interval.spec_id,
      metadataId: interval.metadata_id,
      durationLabel:
        interval.duration_seconds != null
          ? `${(interval.duration_seconds * 1000).toFixed(3)} ms`
          : `${interval.duration} cy`,
    }));
  });

  const applyChartSelection = (
    selection: FrameSelection | null,
  ): ReturnType<typeof markerSelectionBounds> => {
    invalidateDetailRequests();
    setTimerRange(null);
    setFocusedTimer(null);
    const marked = markerSelectionBounds(chartFrames(), selection);
    const bounds = marked
      ? limitToSlice(marked.startCycle, marked.endCycle)
      : marked;
    const next: AnalysisSelection | null = bounds
      ? { kind: "cycles", ...bounds }
      : null;
    setAnalysisSelection(next);
    setSelectedFrame(null);
    setSelectedMarker(null);
    setTimelineDetail(null);
    setGpuTimeline(null);

    setRangeStart(bounds == null ? "" : String(bounds.startCycle));
    setRangeEnd(bounds == null ? "" : String(bounds.endCycle));
    return bounds;
  };

  const onChartSelectionChange = (selection: FrameSelection | null) => {
    setDraftSelection(selection);
  };

  const onChartSelectionCommit = (selection: FrameSelection | null) => {
    setDraftSelection(undefined);
    const bounds = applyChartSelection(selection);
    if (bounds) {
      void loadCaptureTimeline({
        start_cycle: bounds.startCycle,
        end_cycle: bounds.endCycle,
        thread: parseOptionalUnsigned(threadFilter()),
        search: scopeSearch().trim() || undefined,
      });
    }
  };

  const clearAnalysisSelection = () => {
    invalidateDetailRequests();
    setTimerRange(null);
    setFocusedTimer(null);
    setDraftSelection(undefined);
    setThreadFilter("");
    setAnalysisSelection(null);
    setSelectedFrame(null);
    setSelectedMarker(null);
    setTimelineDetail(null);
    setGpuTimeline(null);
    setRangeStart("");
    setRangeEnd("");
  };

  const tabDefs = createMemo(() => {
    const body = dash();
    const scopeTab = provider()?.scopes
      ? [{ id: "scope" as const, label: "Scope", badge: null }]
      : [];
    if (!body)
      return [{ id: "cpu" as const, label: "Timers", badge: null }, ...scopeTab];
    const window = analysisWindow();
    return [
      { id: "overview" as const, label: "Overview", badge: null },
      {
        id: "frames" as const,
        label: "Frames",
        badge: String(window.frames.length),
      },
      {
        id: "cpu" as const,
        label: "Timers",
        badge: String(body.cpu.scopes.length),
      },
      ...scopeTab,
      {
        id: "gpu" as const,
        label: "GPU",
        badge: String(body.gpu.queues.length),
      },
      {
        id: "metrics" as const,
        label: "Counters",
        badge: String(
          body.counters.counters.length + (body.stats.samples?.length ?? 0),
        ),
      },
      {
        id: "memory" as const,
        label: "Memory",
        badge:
          body.memory.allocs.count > 0
            ? String(body.memory.allocs.count)
            : body.memory.scope_count > 0
              ? String(body.memory.scope_count)
              : null,
      },
      {
        id: "io" as const,
        label: "I/O",
        badge:
          body.platform_file.file_count +
            body.loading.package_count +
            body.io_store.backend_count >
          0
            ? String(
                body.platform_file.file_count +
                  body.loading.package_count +
                  body.io_store.backend_count,
              )
            : null,
      },
      {
        id: "concurrency" as const,
        label: "Tasks",
        badge:
          body.tasks.created + body.tasks.wait_count > 0
            ? String(body.tasks.wait_count || body.tasks.created)
            : null,
      },
      {
        id: "annotations" as const,
        label: "Logs & bookmarks",
        badge:
          body.annotations.bookmarks.events + body.logging.messages > 0
            ? String(
                body.annotations.bookmarks.events +
                  body.annotations.regions.completed,
              )
            : null,
      },
      {
        id: "capture" as const,
        label: "Capture",
        badge: String(body.channels.count || body.unmodeled.event_types),
      },
    ];
  });

  const selectWorkbenchTab = (next: WorkbenchTab) => {
    if (next !== "frames" || tab() === next) {
      setTab(next);
      return;
    }
    const paintSpan = beginUtraceSpan({
      name: UTRACE_SPAN.timersTabPaint,
      domain: "render",
      attributes: {
        "utrace.frame_count": visibleFrames().length,
        "utrace.chart_frame_count": chartFrames().length,
      },
    });
    setTab(next);
    void afterNextPaint().then(
      () => {
        endUtraceSpan(paintSpan, {
          attributes: {
            "render.frame_row_count": document.querySelectorAll(
              "[data-utrace-frame-row]",
            ).length,
            "render.svg_count": document.querySelectorAll(
              "[data-utrace-timers-tab] svg",
            ).length,
          },
        });
      },
      (error: unknown) => endUtraceSpan(paintSpan, { error }),
    );
  };

  const onFile = async (next: File) => {
    const interrupted = loadAbort !== null;
    const previousSession = timelineSessionId();
    setBusy(true);
    initialRangeShown = false;
    lastLiveQuery = 0;
    setLiveRevision(0);
    cancelActiveLoad();
    invalidateDetailRequests();
    if (interrupted) cancelWasmParsing();
    resetUtraceTelemetry();
    const loadSpan = beginUtraceSpan({
      name: UTRACE_SPAN.load,
      domain: "browser",
      attributes: {
        "utrace.filename": next.name,
        "utrace.file_bytes": next.size,
      },
    });
    let loadSpanEnded = false;
    const endLoadSpan = (input: { error?: unknown } = {}) => {
      if (loadSpanEnded) return;
      loadSpanEnded = true;
      endUtraceSpan(loadSpan, input);
    };
    const abortController = new AbortController();
    loadAbort = abortController;
    setError(null);
    setFile(next);
    setTimelineSessionId(undefined);
    setFileName(next.name);
    setSelectedFrame(null);
    setSelectedMarker(null);
    setTimelineDetail(null);
    setGpuTimeline(null);
    setRangeStart("");
    setRangeEnd("");
    setThreadFilter("");
    setScopeSearch("");
    setTab("cpu");
    clearAnalysisSelection();
    setFrameMetric("frame_ms");
    setFrameTypeFilter("game");
    setLoadTiming(null);

    setDashboard(null);
    setInventory(null);
    setDecodeProgress({
      protocol_version: 1,
      type: "bootstrap",
      sequence: 0,
      progress: { phase: "reading", bytes_consumed: 0, total_bytes: next.size },
    });
    resetLiveFrames();
    setStreamedBootstrap(undefined);
    const wallStarted = performance.now();
    try {
      if (!interrupted && previousSession)
        await releaseUtraceSessionWithWasm(previousSession);
      abortController.signal.throwIfAborted();
      let latestSequence = -1;
      const dashResult = await parseUtraceProgressWithWasm({
        file: next,
        options: { max_frames: RETAIN_ALL_UTRACE_FRAMES },
        parentSpan: loadSpan,
        onSession: (id) => {
          if (loadAbort === abortController) setTimelineSessionId(id);
        },
        onEvent: (event) => {
          if (loadAbort !== abortController) return;
          if (event.sequence <= latestSequence) return;
          latestSequence = event.sequence;
          setDecodeProgress(event);
          if (event.type === "bootstrap" && event.bootstrap) {
            setStreamedBootstrap(event.bootstrap);
          }
          updateLiveFrames(event);
          if (
            event.type === "snapshot" &&
            event.patch.type === "frames" &&
            timelineSessionId()
          ) {
            const now = performance.now();
            if (!initialRangeShown && event.patch.frames.length) {
              const marker =
                event.patch.frames.find((frame) => frame.frame_type === 0) ??
                event.patch.frames[0];
              initialRangeShown = true;
              liveFramePublisher.flush();
              openInitialRange(liveFrameFromPatch(marker));
              lastLiveQuery = now;
            } else if (now - lastLiveQuery > 1000 && !timelineBusy()) {
              lastLiveQuery = now;
              setLiveRevision(event.progress.bytes_consumed);
              const range = timerRange();
              if (range)
                void loadCaptureTimeline(
                  { ...range, search: scopeSearch().trim() || undefined },
                  true,
                );
            }
          }
          if (event.type === "complete" || event.type === "failed") {
            liveFramePublisher.flush();
          }
          if (event.type === "complete" && event.inventory) {
            setInventory(event.inventory);
          }
        },
        signal: abortController.signal,
      });
      if (loadAbort !== abortController) {
        endLoadSpan();
        return;
      }
      const stateSpan = beginUtraceSpan({
        name: UTRACE_SPAN.dashboardStateCommit,
        domain: "browser",
        parent: loadSpan,
      });
      setDashboard(dashResult.data);
      setTimelineSessionId(dashResult.sessionId);
      setLiveRevision((value) => value + 1);
      if (timerRange())
        void loadCaptureTimeline(
          { ...timerRange()!, search: scopeSearch().trim() || undefined },
          true,
        );
      else if (!initialRangeShown) {
        const marker = chartFrames()[0];
        if (marker || props.slice) {
          initialRangeShown = true;
          openInitialRange(marker);
        }
      }
      setLoadTiming({
        dashboard: dashResult.timing,
        wall_ms: Math.round(performance.now() - wallStarted),
      });
      endUtraceSpan(stateSpan);

      const paintSpan = beginUtraceSpan({
        name: UTRACE_SPAN.dashboardPaint,
        domain: "render",
        parent: loadSpan,
      });
      await afterNextPaint();
      const paintedWallMs = Math.round(performance.now() - wallStarted);
      setLoadTiming({ dashboard: dashResult.timing, wall_ms: paintedWallMs });
      await afterNextPaint();
      endUtraceSpan(paintSpan, {
        attributes: {
          "utrace.frame_count":
            dashResult.data.dashboard.frame_timing?.total_frame_count ?? 0,
          "render.svg_count": document.querySelectorAll("svg").length,
        },
      });
      endLoadSpan();
    } catch (err) {
      endLoadSpan({ error: err });
      if (loadAbort !== abortController) return;
      setDashboard(null);
      setInventory(null);
      setLoadTiming(null);
      if (err instanceof ParseRequestError) {
        setError(err.body.stderr || err.message);
      } else {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (loadAbort === abortController) {
        setBusy(false);
        loadAbort = null;
      }
    }
  };

  const loadCaptureTimeline = async (
    query: {
      start_cycle: number;
      end_cycle: number;
      thread?: number;
      search?: string;
    },
    refresh = false,
  ) => {
    const request = ++timelineRequest;
    if (!refresh) {
      setDraftSelection(undefined);
      gpuRequest += 1;
      setGpuBusy(false);
      setGpuTimeline(null);
      setTimerRange({
        start_cycle: query.start_cycle,
        end_cycle: query.end_cycle,
        thread: query.thread,
      });
      setFocusedTimer(null);
      setTimelineDetail(null);
    }
    const querySpan = beginUtraceSpan({
      name: UTRACE_SPAN.timelineLoad,
      domain: "browser",
      attributes: {
        "utrace.start_cycle": query.start_cycle,
        "utrace.end_cycle": query.end_cycle,
        "utrace.thread_id": query.thread,
        "utrace.search": query.search,
      },
    });
    let querySpanEnded = false;
    const endQuerySpan = (input: { error?: unknown } = {}) => {
      if (querySpanEnded) return;
      querySpanEnded = true;
      endUtraceSpan(querySpan, input);
    };
    setTimelineBusy(true);
    setError(null);
    timelineAbort?.abort();
    const controller = new AbortController();
    timelineAbort = controller;
    try {
      const source = provider();
      if (!source) throw new Error("timeline index is not ready");
      const data = await source.timeline(
        { ...query, limit: TIMELINE_LIMIT },
        { signal: controller.signal, maxBytes: Infinity },
      );
      const detail = { data };
      if (request !== timelineRequest) {
        endQuerySpan();
        return;
      }
      const stateSpan = beginUtraceSpan({
        name: UTRACE_SPAN.timelineStateCommit,
        domain: "browser",
        parent: querySpan,
      });
      setTimelineDetail(detail.data);
      applyPendingFocus(detail.data.timeline.intervals);
      endUtraceSpan(stateSpan);

      const paintSpan = beginUtraceSpan({
        name: UTRACE_SPAN.timelinePaint,
        domain: "render",
        parent: querySpan,
      });
      await afterNextPaint();
      endUtraceSpan(paintSpan, {
        attributes: {
          "utrace.interval_count": detail.data.timeline.interval_count,
          "utrace.returned_intervals": detail.data.timeline.intervals.length,
          "render.timeline_bar_count":
            document.querySelectorAll(".timer-bar").length,
        },
      });
      endQuerySpan();
    } catch (err) {
      endQuerySpan({ error: err });
      if (request !== timelineRequest || isAbort(err)) return;
      setTimelineDetail(null);

      if (err instanceof ParseRequestError) {
        setError(err.body.stderr || err.message);
      } else {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (request === timelineRequest) setTimelineBusy(false);
    }
  };

  const loadGpuFrameTimeline = async (frameNumber: number) => {
    const request = ++gpuRequest;
    const querySpan = beginUtraceSpan({
      name: UTRACE_SPAN.gpuTimelineLoad,
      domain: "browser",
      attributes: { "utrace.frame_number": frameNumber },
    });
    let querySpanEnded = false;
    const endQuerySpan = (input: { error?: unknown } = {}) => {
      if (querySpanEnded) return;
      querySpanEnded = true;
      endUtraceSpan(querySpan, input);
    };
    setGpuBusy(true);
    setError(null);
    try {
      const source = provider();
      if (!source) throw new Error("GPU timeline index is not ready");
      const detail = {
        data: await source.gpuFrame(frameNumber, 2500, { maxBytes: Infinity }),
      };
      if (request !== gpuRequest) {
        endQuerySpan();
        return;
      }
      const stateSpan = beginUtraceSpan({
        name: UTRACE_SPAN.gpuTimelineStateCommit,
        domain: "browser",
        parent: querySpan,
      });
      setGpuTimeline(detail.data.timeline);

      endUtraceSpan(stateSpan);
      if (detail.data.timeline.interval_count === 0) {
        setError(`No GPU timeline retained for frame ${frameNumber}.`);
      }
      const paintSpan = beginUtraceSpan({
        name: UTRACE_SPAN.gpuTimelinePaint,
        domain: "render",
        parent: querySpan,
      });
      await afterNextPaint();
      endUtraceSpan(paintSpan, {
        attributes: {
          "utrace.interval_count": detail.data.timeline.interval_count,
          "render.gpu_row_count": document.querySelectorAll(
            "[data-utrace-gpu-timeline] tbody tr",
          ).length,
        },
      });
      endQuerySpan();
    } catch (err) {
      endQuerySpan({ error: err });
      if (request !== gpuRequest) return;
      setGpuTimeline(null);

      if (err instanceof ParseRequestError) {
        setError(err.body.stderr || err.message);
      } else {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (request === gpuRequest) setGpuBusy(false);
    }
  };

  const loadFrameTimeline = async (
    frameNumber: number,
    sourceDashboard = dashboard(),
  ) => {
    setAnalysisSelection({
      kind: "frames",
      range: { startFrame: frameNumber, endFrame: frameNumber },
    });
    const summary = sourceDashboard?.dashboard.frame_correlation.frames.find(
      (frame) => frame.frame_number === frameNumber,
    );
    if (summary?.cpu_begin_cycle == null || summary.cpu_end_cycle == null) {
      invalidateDetailRequests();
      setTimerRange(null);
      setSelectedFrame(frameNumber);
      setSelectedMarker(null);
      setTimelineDetail(null);
      setError("This frame has no CPU metadata scope bounds to query.");
      return;
    }
    setSelectedFrame(frameNumber);
    setSelectedMarker(null);
    setRangeStart(String(summary.cpu_begin_cycle));
    setRangeEnd(String(summary.cpu_end_cycle));
    await loadCaptureTimeline({
      start_cycle: summary.cpu_begin_cycle,
      end_cycle: summary.cpu_end_cycle,
      thread: parseOptionalUnsigned(threadFilter()),
      search: scopeSearch().trim() || undefined,
    });
  };

  const loadMarkerTimeline = async (marker: FrameTimingSummary) => {
    setSelectedFrame(null);
    setSelectedMarker(marker);
    setAnalysisSelection({
      kind: "cycles",
      startCycle: marker.begin_cycle,
      endCycle: marker.end_cycle,
    });
    setRangeStart(String(marker.begin_cycle));
    setRangeEnd(String(marker.end_cycle));
    await loadCaptureTimeline({
      start_cycle: marker.begin_cycle,
      end_cycle: marker.end_cycle,
      thread: parseOptionalUnsigned(threadFilter()),
      search: scopeSearch().trim() || undefined,
    });
  };

  const onSelectFrame = async (frameNumber: number) => {
    await loadFrameTimeline(frameNumber);
  };

  const onTimelineQuery = async (event: SubmitEvent) => {
    event.preventDefault();
    const startCycle = parseOptionalUnsigned(rangeStart());
    const endCycle = parseOptionalUnsigned(rangeEnd());
    const thread = parseOptionalUnsigned(threadFilter());
    if (startCycle == null || endCycle == null) {
      setError(
        "Enter both CPU cycle bounds to query the capture-wide timeline.",
      );
      return;
    }
    if (startCycle >= endCycle) {
      setError("The range end must be after its start.");
      return;
    }
    if (thread != null && thread > 65_535) {
      setError("Thread id must fit in an unsigned 16-bit value.");
      return;
    }
    const limited = limitToSlice(startCycle, endCycle);
    setRangeStart(String(limited.startCycle));
    setRangeEnd(String(limited.endCycle));
    setSelectedFrame(null);
    setSelectedMarker(null);
    setAnalysisSelection({ kind: "cycles", ...limited });
    await loadCaptureTimeline({
      start_cycle: limited.startCycle,
      end_cycle: limited.endCycle,
      thread,
      search: scopeSearch().trim() || undefined,
    });
  };

  const jumpToCycles = async (
    requestedStart: number,
    requestedEnd: number,
    options: { keepFocusLabel?: boolean } = {},
  ) => {
    if (!options.keepFocusLabel) setFocusLabel(undefined);
    const { startCycle: start, endCycle: end } = limitToSlice(
      requestedStart,
      requestedEnd,
    );
    setRangeStart(String(start));
    setRangeEnd(String(end));
    setSelectedFrame(null);
    setSelectedMarker(null);
    setAnalysisSelection({ kind: "cycles", startCycle: start, endCycle: end });
    await loadCaptureTimeline({
      start_cycle: start,
      end_cycle: end,
      thread: parseOptionalUnsigned(threadFilter()),
      search: scopeSearch().trim() || undefined,
    });
  };

  let pendingWindow = 0;
  const jumpToWindow = (index: number) => {
    const window = props.slice?.windows[index];
    if (!window) return;
    pendingWindow = index;
    if (!provider()) return;
    initialRangeShown = true;
    void jumpToCycles(window.startCycle, window.endCycle);
  };
  function openInitialRange(marker: FrameTimingSummary | undefined) {
    if (props.slice) jumpToWindow(pendingWindow);
    else if (marker) void loadMarkerTimeline(marker);
  }

  /** Select the focus scope on the tracks, or resolve it through the index. */
  function applyPendingFocus(intervals: UtraceTimelineQuery["timeline"]["intervals"]) {
    const focus = pendingFocus;
    pendingFocus = undefined;
    if (focus?.specId != null) {
      const match = intervals.find((interval) => interval.spec_id === focus.specId);
      setFocusedTimer({ specId: focus.specId, metadataId: match?.metadata_id });
      return;
    }
    const names = focus?.names;
    if (!names?.length) return;
    const wanted = new Set(names);
    const match = intervals
      .filter((interval) => wanted.has(interval.name))
      .sort((a, b) => b.duration - a.duration)[0];
    if (match) {
      setFocusedTimer({ specId: match.spec_id, metadataId: match.metadata_id });
      setScopeTarget({ specId: match.spec_id, name: match.name });
    } else {
      setScopeTarget({ name: names[0] });
    }
    if (provider()?.scopes) setTab("scope");
  }

  const focusOn = (focus: WorkspaceFocus) => {
    pendingFocus = focus.scopes?.length ? { names: [...focus.scopes] } : undefined;
    setFocusLabel(focus.label);
    setFocusedTimer(null);
    void jumpToCycles(focus.startCycle, focus.endCycle, { keepFocusLabel: true });
  };
  createEffect(
    on(
      () => props.focusRange,
      (focus) => {
        if (focus && provider()) untrack(() => focusOn(focus));
      },
      // The index effect below opens the first focus.
      { defer: true },
    ),
  );

  // Index mode: nothing to parse; the frame table and manifest are at hand.
  createEffect(
    on(
      () => props.index,
      (index) => {
        if (!index) return;
        untrack(() => {
          invalidateDetailRequests();
          setError(null);
          setDashboard(null);
          setInventory(null);
          setFileName(index.handle.manifest.source.name);
          setIndexIo(index.handle.io);
          if (props.focusRange) focusOn(props.focusRange);
          else {
            const first = typedFrames()[0];
            if (first) void loadMarkerTimeline(first);
          }
        });
        onCleanup(index.handle.onIo(setIndexIo));
      },
    ),
  );

  /** Zoomed in: ask the provider for the visible range at full detail. */
  const onViewportChange = (domain: [number, number] | null) => {
    viewportAbort?.abort();
    viewportAbort = null;
    const source = provider();
    const range = timerRange();
    if (!domain || !source?.refinesViewport || !range) {
      setViewportDetail(null);
      setViewportBusy(false);
      return;
    }
    const start = Math.max(range.start_cycle, Math.floor(domain[0]));
    const end = Math.min(range.end_cycle, Math.ceil(domain[1]));
    if (end <= start) return;
    const controller = new AbortController();
    viewportAbort = controller;
    setViewportBusy(true);
    void source
      .timeline(
        {
          start_cycle: start,
          end_cycle: end,
          thread: range.thread,
          search: scopeSearch().trim() || undefined,
          limit: TIMELINE_LIMIT,
        },
        { signal: controller.signal, maxBytes: Infinity },
      )
      .then(
        (result) => {
          if (viewportAbort !== controller) return;
          setViewportDetail({
            domain: [start, end],
            intervals: result.timeline.intervals,
            returned: result.timeline.intervals.length,
            total: result.timeline.interval_count,
          });
          setViewportBusy(false);
        },
        (err: unknown) => {
          if (viewportAbort !== controller || isAbort(err)) return;
          setViewportBusy(false);
          setError(err instanceof Error ? err.message : String(err));
        },
      );
  };
  const viewportStatus = () => {
    if (viewportBusy()) return "Loading visible range…";
    const detail = viewportDetail();
    if (!detail) return undefined;
    return detail.returned < detail.total
      ? `Visible range: longest ${detail.returned.toLocaleString()} of ${detail.total.toLocaleString()} spans`
      : `Visible range: all ${detail.total.toLocaleString()} spans`;
  };

  /** Index mode: the capture-wide panels come from the embedded dashboard. */
  const loadIndexDashboard = async () => {
    const index = props.index;
    if (!index || dashboardLoading()) return;
    setDashboardLoading(true);
    try {
      const [loadedDashboard, loadedInventory] = await Promise.all([
        index.handle.request({ kind: "dashboard" }, { maxBytes: Infinity }),
        index.handle.hasSection("inventory")
          ? index.handle.request({ kind: "inventory" }, { maxBytes: Infinity })
          : Promise.resolve(undefined),
      ]);
      if (props.index !== index) return;
      const envelope = { schema_version: 2, status: "ok" as const, path: index.handle.label };
      if (loadedDashboard.data) {
        setDashboard({ ...envelope, dashboard: loadedDashboard.data } as UtraceDashboard);
      }
      if (loadedInventory?.data) {
        setInventory({ ...envelope, inventory: loadedInventory.data } as UtraceInventory);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setDashboardLoading(false);
    }
  };
  const indexDashboardBytes = () => props.index?.handle.sectionBytes("dashboard");

  // Selecting a timer also points the scope inspector at it.
  createEffect(
    on(focusedTimer, (timer) => {
      if (!timer) return;
      const current = untrack(scopeTarget);
      if (current?.specId === timer.specId) return;
      const named = untrack(timelineDetail)?.timeline.intervals.find(
        (interval) => interval.spec_id === timer.specId,
      );
      setScopeTarget({ specId: timer.specId, name: named?.name });
    }),
  );
  const jumpToInstance = (instance: { begin_cycle: number; end_cycle: number; spec_id: number; name: string }) => {
    const span = Math.max(1, instance.end_cycle - instance.begin_cycle);
    const pad = Math.max(1, Math.round(span * 0.1));
    setScopeTarget({ specId: instance.spec_id, name: instance.name });
    pendingFocus = { specId: instance.spec_id };
    setFocusLabel(`Instance of ${instance.name}`);
    void jumpToCycles(Math.max(0, instance.begin_cycle - pad), instance.end_cycle + pad, { keepFocusLabel: true });
  };
  createEffect(
    on(
      () => props.focusWindow,
      (focus) => {
        if (focus) untrack(() => jumpToWindow(focus.index));
      },
    ),
  );
  createEffect(
    on(
      () => props.source,
      (source) => {
        if (source) untrack(() => void onFile(source));
      },
    ),
  );
  const selectionCycles = createMemo(() => {
    const selected = analysisSelection();
    if (selected?.kind === "cycles") return selected;
    const window = analysisWindow();
    return window.startCycle != null && window.endCycle != null
      ? { startCycle: window.startCycle, endCycle: window.endCycle }
      : null;
  });
  const activeWindow = createMemo(() => {
    const windows = props.slice?.windows;
    const cycles = selectionCycles();
    return windows && cycles
      ? windowForRange(windows, cycles.startCycle, cycles.endCycle)
      : undefined;
  });
  const fullRangeLabel = () => (props.slice ? "All windows" : "Full capture");
  /**
   * The whole capture. A session has capture-wide totals at hand; an index
   * opens the whole range instead (tracks from its overview levels, timers
   * behind the byte budget).
   */
  const showFullRange = () => {
    const manifest = props.index?.handle.manifest;
    if (!manifest) {
      clearAnalysisSelection();
      return;
    }
    const frames = typedFrames();
    const start = manifest.begin_cycle ?? frames[0]?.begin_cycle;
    const end = manifest.end_cycle ?? frames[frames.length - 1]?.end_cycle;
    if (start == null || end == null || end <= start) {
      clearAnalysisSelection();
      return;
    }
    setFocusLabel("The whole capture");
    void jumpToCycles(start, end, { keepFocusLabel: true });
  };

  const selectedMarkerIndex = createMemo(() => {
    const marker = selectedMarker();
    return marker
      ? chartFrames().findIndex(
          (frame) =>
            frame.frame_number === marker.frame_number &&
            frame.frame_type === marker.frame_type,
        )
      : -1;
  });
  const stepFrame = (delta: number) => {
    const index = selectedMarkerIndex();
    const marker = chartFrames()[index < 0 ? 0 : index + delta];
    if (marker) void loadMarkerTimeline(marker);
  };
  const readingPercent = () => {
    const event = decodeProgress();
    return event &&
      event.type !== "failed" &&
      event.progress.phase === "reading"
      ? Math.min(
          100,
          (100 * event.progress.bytes_consumed) /
            Math.max(1, file()?.size ?? 0),
        )
      : undefined;
  };

  return (
    <section class="page page-wide insights-workspace">
      <header class="workspace-sessionbar">
        <div class="workspace-session-title">
          <span class="workspace-app-icon" aria-hidden="true">
            ▥
          </span>
          <div>
            <p class="eyebrow">{props.eyebrow ?? "Timing Insights"}</p>
            <h1>{props.title ?? fileName() ?? "UTrace workspace"}</h1>
          </div>
          <Show when={dashboard()}>
            <span class="session-ready" data-utrace-dashboard-ready>
              Ready
            </span>
          </Show>
        </div>
        <div class="workspace-session-actions">
          <Show when={loadTiming()}>
            {(timing) => (
              <span
                class="workspace-load-time"
                title={
                  timing().dashboard
                    ? formatParseTiming(timing().dashboard!)
                    : undefined
                }
              >
                Opened in {(timing().wall_ms / 1000).toFixed(2)} s
              </span>
            )}
          </Show>
          {props.headerActions}
          <Show when={!props.source && !props.index}>
            <a class="btn ghost compact" href="/utrace/compare">
              Compare captures ↗
            </a>
          </Show>
          <Show when={file() && !props.source}>
            <DropZone
              accept=".utrace"
              label="Open capture"
              hint=""
              compact
              onFile={onFile}
            />
          </Show>
        </div>
      </header>
      <Show when={props.slice}>
        {(slice) => (
          <SliceWindowStrip
            windows={slice().windows}
            keptMs={slice().keptMs}
            rangeMs={slice().rangeMs}
            activeIndex={activeWindow()?.index}
            edgeFrames={slicedFrames()?.edge ?? 0}
            notice={sliceNotice()}
            disabled={!provider()}
            onSelect={jumpToWindow}
          />
        )}
      </Show>
      <Show when={!file() && !props.source && !props.index}>
        <section class="workspace-welcome">
          <div class="welcome-copy">
            <p class="eyebrow">Your capture. Your machine.</p>
            <h2>See where the time goes.</h2>
            <p>
              Explore frames, follow CPU scopes, and inspect GPU work. Open a
              trace to start profiling, entirely in your browser.
            </p>
            <div class="welcome-steps">
              <span>
                <b>01</b> Open a capture
              </span>
              <span>
                <b>02</b> Select a slow frame
              </span>
              <span>
                <b>03</b> Follow its timers
              </span>
            </div>
          </div>
          <DropZone
            accept=".utrace"
            label="Open a .utrace capture"
            hint="Drop a file here or click to browse. Files stay on your device."
            busy={busy()}
            onFile={onFile}
          />
        </section>
      </Show>
      <Show when={error()}>
        <div class="banner error" role="alert">
          <strong>Unable to complete this operation</strong>
          <pre>{error()}</pre>
        </div>
      </Show>
      <Show when={busy()}>
        <section class="workspace-progress" role="status" aria-live="polite">
          <div>
            <strong>{progressPhase(decodeProgress())}</strong>
            <span>{progressPercent(decodeProgress(), file()?.size ?? 0)}</span>
          </div>
          <Show
            when={readingPercent() != null}
            fallback={<progress max={100} />}
          >
            <progress max={100} value={readingPercent() ?? 0} />
          </Show>
          <button
            class="btn compact"
            onClick={() => cancelActiveLoad({ flushLiveFrames: true })}
          >
            Cancel
          </button>
        </section>
      </Show>
      <Show when={dashboard() || liveFrameTiming().length > 0 || props.index}>
        <section class="workspace-navigator" aria-label="Capture navigator">
          <div class="workspace-panel-heading">
            <h2>Frames</h2>
            <span class="muted">
              {chartFrames().length.toLocaleString()} markers
              {props.slice
                ? ` in ${props.slice.windows.length} kept window${props.slice.windows.length === 1 ? "" : "s"}`
                : ""}
            </span>
            <div class="workspace-controls">
              <label>
                Frame type{" "}
                <select
                  value={frameTypeFilter()}
                  onChange={(event) => {
                    clearAnalysisSelection();
                    setFrameTypeFilter(
                      event.currentTarget.value as TraceFrameTypeFilter,
                    );
                  }}
                >
                  <option value="game">Game</option>
                  <option value="rendering">Rendering</option>
                  <option value="all">All types</option>
                </select>
              </label>
              <label>
                Budget{" "}
                <select
                  value={targetFps()}
                  onChange={(event) =>
                    setTargetFps(Number(event.currentTarget.value))
                  }
                >
                  <option value="30">30 FPS</option>
                  <option value="60">60 FPS</option>
                  <option value="120">120 FPS</option>
                  <option value="144">144 FPS</option>
                </select>
              </label>
              <button
                class="btn compact worst-frame-button"
                disabled={!provider() || !triage().worst}
                onClick={() => {
                  const worst = triage().worst;
                  if (worst) void loadMarkerTimeline(worst.frame);
                }}
              >
                Worst marker{" "}
                <Show when={triage().worst}>
                  {(worst) => <span>{worst().frameMs.toFixed(2)} ms ↗</span>}
                </Show>
              </button>
            </div>
          </div>
          <FrameCostBrushChart
            frames={chartFrames()}
            cycleFrequency={
              cycleFrequency() ?? streamedBootstrap()?.prologue?.cycle_frequency
            }
            selection={chartSelection()}
            onSelectionChange={onChartSelectionChange}
            onSelectionCommit={onChartSelectionCommit}
            onSelectionClear={showFullRange}
            metric={frameMetric()}
            onMetricChange={setFrameMetric}
            height={130}
            renderPointBudget={LIVE_FRAME_RENDER_POINT_BUDGET}
            segments={navigatorSegments()}
            clearLabel={fullRangeLabel()}
          />
        </section>
      </Show>
      <Show when={dashboard() || liveFrameTiming().length > 0 || props.index}>
        <section class="workspace-timing" aria-label="Timing view">
          <div class="workspace-panel-heading">
            <h2>Timing view</h2>
            <Show when={busy()}>
              <span class="workspace-notice" data-live-analysis>
                Partial results · analysis continues
              </span>
            </Show>
            <span class="muted">
              {analysisWindowDuration() ?? "Select a range to inspect"}
            </span>
            <div class="workspace-controls">
              <button
                class="btn ghost compact"
                aria-label="Previous frame"
                disabled={selectedMarkerIndex() <= 0}
                onClick={() => stepFrame(-1)}
              >
                ←
              </button>
              <button
                class="btn ghost compact"
                aria-label="Next frame"
                disabled={
                  chartFrames().length === 0 ||
                  selectedMarkerIndex() >= chartFrames().length - 1
                }
                onClick={() => stepFrame(1)}
              >
                →
              </button>
              <label>
                Thread{" "}
                <select
                  disabled={!timerRange()}
                  value={threadFilter()}
                  onChange={(event) => {
                    setThreadFilter(event.currentTarget.value);
                    const range = timerRange();
                    if (range)
                      void loadCaptureTimeline({
                        ...range,
                        thread: parseOptionalUnsigned(
                          event.currentTarget.value,
                        ),
                      });
                  }}
                >
                  <option value="">All threads</option>
                  <For each={threadOptions()}>
                    {(thread) => (
                      <option value={thread.id}>
                        {thread.name} ({thread.id})
                      </option>
                    )}
                  </For>
                </select>
              </label>
              <Show when={timerRange()}>
                <button class="btn ghost compact" onClick={showFullRange}>
                  {fullRangeLabel()}
                </button>
              </Show>
              <Show when={timelineBusy()}>
                <span role="status">Loading tracks…</span>
              </Show>
            </div>
          </div>
          <Show when={focusLabel()}>
            <p class="workspace-focus-label" data-workspace-focus>
              <span>Looking at</span> {focusLabel()}
            </p>
          </Show>
          <Show when={analysisSelection()}>
            <div class="workspace-selection" data-analysis-range>
              <span>Selected range</span>
              <strong>
                {selectedMarker()
                  ? markerCaption(selectedMarker()!)
                  : selectedFrame() != null
                    ? frameCaption(selectedFrame()!)
                    : analysisWindowDuration()}
              </strong>
              <Show
                when={frames().length > 0 || !props.index}
                fallback={
                  <span>
                    {framesInSelection().toLocaleString()} frame
                    {framesInSelection() === 1 ? "" : "s"} in range
                  </span>
                }
              >
                <span>
                  {analysisWindow().frames.length.toLocaleString()} correlated
                  frames
                </span>
              </Show>
              <button
                class="btn ghost compact"
                onClick={clearAnalysisSelection}
              >
                Clear range
              </button>
            </div>
          </Show>
          <div
            class="workspace-track-scroll"
            style={{ height: `${timingHeight()}px` }}
          >
            <Show
              when={timelineDetail()?.timeline}
              fallback={
                <div class="workspace-empty-tracks">
                  <span aria-hidden="true">↔</span>
                  <h3>
                    {timelineBusy()
                      ? "Loading CPU tracks…"
                      : "Choose a time range"}
                  </h3>
                  <p>
                    Select frames above, jump to the worst marker, or choose a
                    frame in the Frames panel.
                  </p>
                </div>
              }
            >
              {(timeline) => (
                <ScopeTimeline
                  title="CPU tracks"
                  begin={timeline().begin_cycle}
                  end={timeline().end_cycle}
                  cycleFrequency={cycleFrequency()}
                  truncated={timeline().truncated || timeline().index.truncated}
                  totalIntervalCount={timeline().interval_count}
                  intervals={cpuTimelineIntervals()}
                  focusedTimer={focusedTimer()}
                  onSelectTimer={setFocusedTimer}
                  onSelectRange={(begin, end) =>
                    void jumpToCycles(Math.round(begin), Math.round(end))
                  }
                  onViewportChange={
                    provider()?.refinesViewport ? onViewportChange : undefined
                  }
                  viewportStatus={viewportStatus()}
                  empty="No CPU intervals match this range and thread."
                />
              )}
            </Show>
          </div>
          <details class="workspace-exact-range">
            <summary>Exact CPU cycle range</summary>
            <form class="timeline-query-fields" onSubmit={onTimelineQuery}>
              <label>
                Start cycle
                <input
                  aria-label="Start cycle"
                  inputmode="numeric"
                  value={rangeStart()}
                  onInput={(event) => setRangeStart(event.currentTarget.value)}
                />
              </label>
              <label>
                End cycle
                <input
                  aria-label="End cycle"
                  inputmode="numeric"
                  value={rangeEnd()}
                  onInput={(event) => setRangeEnd(event.currentTarget.value)}
                />
              </label>
              <button
                class="btn compact"
                disabled={timelineBusy()}
                type="submit"
              >
                Query range
              </button>
            </form>
          </details>
        </section>
        <WorkspaceSplitter height={timingHeight()} onHeight={setTimingHeight} />
        <section class="workspace-details" aria-label="Analysis details">
          <nav class="workspace-detail-tabs" aria-label="Analysis sections">
            <Show when={props.index && !dash() && indexDashboardBytes()}>
              <button
                type="button"
                class="workspace-tab-load"
                disabled={dashboardLoading()}
                onClick={() => void loadIndexDashboard()}
                title="Frames, GPU, counters, memory, I/O, tasks, logs and capture details for the whole capture, from the dashboard the index embeds."
                data-load-dashboard
              >
                {dashboardLoading()
                  ? "Loading capture panels…"
                  : `Load capture panels · ${formatMiB(indexDashboardBytes() ?? 0)}`}
              </button>
            </Show>
            <For each={tabDefs()}>
              {(item) => (
                <button
                  type="button"
                  classList={{ active: tab() === item.id }}
                  aria-pressed={tab() === item.id}
                  onClick={() => selectWorkbenchTab(item.id)}
                >
                  {item.label}
                  <Show when={item.badge}>
                    <span>{item.badge}</span>
                  </Show>
                </button>
              )}
            </For>
          </nav>
          <Show when={props.slice}>
            {(slice) => (
              <p class="workspace-notice slice-scope-notice" data-slice-scope>
                Slice: totals in these panels cover only the{" "}
                {slice().windows.length === 1
                  ? "kept window"
                  : `${slice().windows.length} kept windows`}{" "}
                (
                {(slice().keptMs / 1000).toFixed(2)} s of the{" "}
                {(slice().rangeMs / 1000).toFixed(2)} s range), not the whole
                run. Use the run overview for whole-run timers.
              </p>
            )}
          </Show>
          <div class="workspace-detail-body">
            <Show when={tab() === "cpu"}>
              <TimerStatistics
                wideTitle={
                  props.slice
                    ? "Timers in all kept windows"
                    : props.index && !dash()
                      ? "Timers"
                      : undefined
                }
                wideSubtitle={
                  props.slice
                    ? "Inclusive totals across the kept windows only. Select a range inside a window to recompute its timers."
                    : props.index && !dash()
                      ? "Select a frame or range: the index computes timers for the range you choose. Load the capture panels for capture-wide totals."
                      : undefined
                }
                provider={provider()}
                range={timerRange()}
                scopes={dash()?.cpu.scopes ?? []}
                revision={liveRevision()}
                partial={busy()}
                cycleFrequency={cycleFrequency()}
                selected={focusedTimer()}
                onSelect={setFocusedTimer}
              />
            </Show>
            <Show when={tab() === "scope" && provider()?.scopes}>
              {(scopes) => (
                <ScopeInspector
                  scopes={scopes()}
                  target={scopeTarget()}
                  range={timerRange()}
                  cycleFrequency={cycleFrequency()}
                  originCycle={
                    props.index?.originCycle ?? chartFrames()[0]?.begin_cycle
                  }
                  threadNames={threadNames()}
                  onJump={jumpToInstance}
                  onSelectScope={setScopeTarget}
                />
              )}
            </Show>
            <Show when={tab() === "frames"}>
              <div data-utrace-timers-tab>
                <FrameBrowser
                  frames={visibleFrames()}
                  selectedFrame={selectedFrame()}
                  onSelect={onSelectFrame}
                  presentFrame={presentFrame}
                />
              </div>
            </Show>
            <Show when={tab() === "overview"}>
              <FramePercentileTable
                frames={visibleFrames()}
                cycleFrequency={cycleFrequency()}
              />
              <OverviewPanel
                dash={() => dash()!}
                window={analysisWindow}
                inventory={inventory}
                onOpenFrames={() => selectWorkbenchTab("frames")}
              />
            </Show>
            <Show when={tab() === "gpu"}>
              <GpuPanel
                dash={() => dash()!}
                window={analysisWindow}
                gpuTimeline={gpuTimeline}
                gpuBusy={gpuBusy}
                onLoadGpuFrame={(number) => void loadGpuFrameTimeline(number)}
              />
            </Show>
            <Show when={tab() === "metrics"}>
              <MetricsPanel dash={() => dash()!} window={analysisWindow} />
            </Show>
            <Show when={tab() === "memory"}>
              <MemoryPanel dash={() => dash()!} window={analysisWindow} />
            </Show>
            <Show when={tab() === "io"}>
              <IoPanel dash={() => dash()!} window={analysisWindow} />
            </Show>
            <Show when={tab() === "concurrency"}>
              <ConcurrencyPanel
                dash={() => dash()!}
                window={analysisWindow}
                onJumpCycles={jumpToCycles}
              />
            </Show>
            <Show when={tab() === "annotations"}>
              <AnnotationsPanel
                dash={() => dash()!}
                window={analysisWindow}
                onJumpCycles={jumpToCycles}
              />
            </Show>
            <Show when={tab() === "capture"}>
              <CapturePanel dash={() => dash()!} inventory={inventory} />
            </Show>
          </div>
        </section>
        <footer class="workspace-status">
          <span class="session-ready-dot" />
          {props.index
            ? `Index · ${props.index.handle.label}`
            : props.slice
              ? `Run bundle slice · ${props.slice.windows.length} windows`
              : "Local capture"}
          <span>
            {file() ? (file()!.size / 1_000_000).toFixed(1) + " MB" : ""}
          </span>
          <Show when={props.index && indexIo()}>
            {(io) => (
              <span data-index-io title="Byte-range reads of the index so far">
                {io().requests.toLocaleString()} requests ·{" "}
                {formatMiB(io().bytes)} of{" "}
                {formatMiB(props.index!.handle.size)} read
              </span>
            )}
          </Show>
          <Show when={dash()}>
            <span>
              {(dash()?.cpu.scopes.length ?? 0).toLocaleString()} timers
            </span>
          </Show>
          <span>
            {triage().overBudget.length.toLocaleString()} frames over budget
          </span>
          <span class="workspace-status-end">
            {props.index?.handle.source.kind === "url"
              ? "Read by range requests"
              : "Files stay on this device"}
          </span>
        </footer>
      </Show>
    </section>
  );
}

function intervalKey(interval: {
  thread_id: number;
  start_cycle: number;
  spec_id: number;
  metadata_id?: number;
}): string {
  return `${interval.thread_id}-${interval.start_cycle}-${interval.spec_id}-${interval.metadata_id ?? ""}`;
}

function parseOptionalUnsigned(value: string): number | undefined {
  const trimmed = value.trim();
  if (trimmed === "") return undefined;
  const parsed = Number(trimmed);
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : undefined;
}
