import { useSearchParams } from "@solidjs/router";
import {
  For,
  Match,
  Show,
  Switch,
  batch,
  createEffect,
  createMemo,
  createSignal,
  on,
  onCleanup,
} from "solid-js";
import { TimingWorkspace, type WorkspaceFocus } from "../components/utrace/TimingWorkspace";
import "../components/utrace/workspace.css";
import "../components/utrace/run/run-view.css";
import "../components/utrace/run/index-run.css";
import { BundlePicker } from "../components/utrace/run/BundlePicker";
import { DigestFrameChart, type ChartRegime, type ChartWindow } from "../components/utrace/run/DigestFrameChart";
import { FindingsPanel } from "../components/utrace/run/FindingsPanel";
import { BookmarkList, IndexInfoPanel, ioSummary } from "../components/utrace/run/IndexPanels";
import { RunCallTrees } from "../components/utrace/run/RunCallTrees";
import { AnnotationsSummary, CaptureInfoPanel, RegimeTable, WorkerPanel } from "../components/utrace/run/RunPanels";
import { RunTimerTables } from "../components/utrace/run/RunTimerTables";
import { formatBytes } from "../lib/format";
import type { TraceDigest } from "../lib/run-bundle/digest";
import type { FindingLook } from "../lib/run-bundle/findings";
import {
  loadDigest,
  loadManifest,
  loadSlice,
  localBundleSource,
  problemTitle,
  urlBundleSource,
  type BundleSource,
} from "../lib/run-bundle/load";
import type { BundleManifest } from "../lib/run-bundle/manifest";
import { clampToWindow, frameSeries, windowViews, type FrameSeriesPoint } from "../lib/run-bundle/view";
import { IndexHandle, IndexQueryError, type IndexSource } from "../lib/utrace-index/client";
import {
  frameSummaries,
  indexFrameSeries,
  loadIndexOverview,
  percentileMs,
  type IndexOverview,
} from "../lib/utrace-index/run-index";

type OverviewTab = "regimes" | "timers" | "trees" | "workers" | "annotations" | "capture";

type SliceState =
  | { status: "idle" }
  | { status: "loading"; loaded: number; total?: number }
  | { status: "ready"; file: File; compressed: boolean }
  | { status: "error"; title: string; message: string };

/** The bundle's index, when it names one (or when an index was opened alone). */
type IndexState =
  | { status: "none" }
  | { status: "opening" }
  | { status: "ready"; handle: IndexHandle }
  | { status: "error"; title: string; message: string };

type Problem = { title: string; message: string };

const TABS: { id: OverviewTab; label: string; needsDigest: boolean }[] = [
  { id: "timers", label: "Timers", needsDigest: true },
  { id: "trees", label: "Call trees", needsDigest: true },
  { id: "regimes", label: "Regimes", needsDigest: true },
  { id: "workers", label: "Workers", needsDigest: true },
  { id: "annotations", label: "Logs & bookmarks", needsDigest: true },
  { id: "capture", label: "Capture", needsDigest: false },
];

function describeError(error: unknown): Problem {
  if (error instanceof IndexQueryError) {
    const titles: Record<string, string> = {
      "range-ignored": "The server does not support range requests",
      network: "Index server unreachable",
      http: "Index download failed",
      headers: "The server's range answers are unusable",
      changed: "The index changed on the server",
    };
    return { title: titles[error.kind] ?? "Could not read this index", message: error.message };
  }
  return {
    title: problemTitle(error),
    message: error instanceof Error ? error.message : String(error),
  };
}

function isIndexName(name: string): boolean {
  return /\.utidx$/i.test(name.replace(/[?#].*$/, ""));
}

/** `fnv1a64:0123…` in either the bundle's or the index's spelling. */
function sameFingerprint(a: string, b: string): boolean {
  const normal = (value: string) => value.toLowerCase().replace(/^fnv1a64:/, "").padStart(16, "0");
  return normal(a) === normal(b);
}

export default function UtraceRunPage() {
  const [params, setParams] = useSearchParams<{ bundle?: string; index?: string }>();
  const [sourceLabel, setSourceLabel] = createSignal<string>();
  const [source, setSource] = createSignal<BundleSource>();
  const [manifest, setManifest] = createSignal<BundleManifest>();
  const [digest, setDigest] = createSignal<TraceDigest>();
  const [phase, setPhase] = createSignal<"empty" | "manifest" | "digest" | "ready" | "error">("empty");
  const [problem, setProblem] = createSignal<Problem>();
  const [slice, setSlice] = createSignal<SliceState>({ status: "idle" });
  const [index, setIndex] = createSignal<IndexState>({ status: "none" });
  const [indexOverview, setIndexOverview] = createSignal<IndexOverview>();
  const [view, setView] = createSignal<"overview" | "workspace">("overview");
  const [workspaceOpened, setWorkspaceOpened] = createSignal(false);
  const [focus, setFocus] = createSignal<{ index: number; nonce: number }>();
  const [rangeFocus, setRangeFocus] = createSignal<WorkspaceFocus>();
  const [highlight, setHighlight] = createSignal<FindingLook>();
  const [tab, setTab] = createSignal<OverviewTab>("timers");
  const [timings, setTimings] = createSignal<{ overviewMs?: number; sliceMs?: number }>({});
  let generation = 0;
  let abort: AbortController | null = null;
  let loadedUrl: string | undefined;
  let focusNonce = 0;

  const closeIndex = () => {
    const current = index();
    if (current.status === "ready") current.handle.close();
  };
  onCleanup(() => {
    abort?.abort();
    closeIndex();
  });

  const reset = () => {
    abort?.abort();
    abort = new AbortController();
    generation += 1;
    closeIndex();
    setManifest(undefined);
    setDigest(undefined);
    setProblem(undefined);
    setSlice({ status: "idle" });
    setIndex({ status: "none" });
    setIndexOverview(undefined);
    setView("overview");
    setWorkspaceOpened(false);
    setFocus(undefined);
    setRangeFocus(undefined);
    setHighlight(undefined);
    setTimings({});
    return { token: generation, signal: abort.signal };
  };

  // ---- Opening a bundle ------------------------------------------------------

  const open = async (next: BundleSource) => {
    const { token, signal } = reset();
    const started = performance.now();
    const current = () => token === generation;
    setSource(next);
    setSourceLabel(next.label);
    setPhase("manifest");
    try {
      const loadedManifest = await loadManifest(next, signal);
      if (!current()) return;
      setManifest(loadedManifest);
      setPhase("digest");
      // With an index, drilling in reads the index and the slice is not
      // needed; otherwise the slice downloads alongside the digest so
      // drilling in is quick. The overview never waits for either.
      if (loadedManifest.files.index) void openBundleIndex(next, loadedManifest, token, signal, started);
      else void fetchSlice(next, loadedManifest, token, signal, started);
      const loadedDigest = await loadDigest(next, loadedManifest, signal);
      if (!current()) return;
      setDigest(loadedDigest);
      setPhase("ready");
      setTimings((value) => ({ ...value, overviewMs: Math.round(performance.now() - started) }));
    } catch (error) {
      if (!current() || signal.aborted) return;
      setProblem(describeError(error));
      setPhase("error");
    }
  };

  const openBundleIndex = async (
    from: BundleSource,
    bundle: BundleManifest,
    token: number,
    signal: AbortSignal,
    started: number,
  ) => {
    const ref = bundle.files.index!;
    const indexSource = from.indexSource(ref.path);
    const fallBack = (title: string, message: string) => {
      if (token !== generation) return;
      setIndex({ status: "error", title, message: `${message} Using the slice instead.` });
      void fetchSlice(from, bundle, token, signal, started);
    };
    if (!indexSource) {
      fallBack("Bundle index not chosen", `The bundle names ${ref.path}, which was not among the chosen files.`);
      return;
    }
    setIndex({ status: "opening" });
    try {
      const handle = await IndexHandle.open(indexSource, signal);
      if (token !== generation) {
        handle.close();
        return;
      }
      if (handle.size !== ref.bytes || !sameFingerprint(handle.sourceFingerprint, bundle.source.fingerprint)) {
        handle.close();
        fallBack(
          "Bundle index does not match",
          `${ref.path} has ${handle.size.toLocaleString("en-US")} bytes and describes capture ${handle.sourceFingerprint}; the manifest expects ${ref.bytes.toLocaleString("en-US")} bytes of an index of ${bundle.source.fingerprint}.`,
        );
        return;
      }
      setIndex({ status: "ready", handle });
      const overview = await loadIndexOverview(handle, signal);
      if (token !== generation) return;
      setIndexOverview(overview);
    } catch (error) {
      if (token !== generation || signal.aborted) return;
      const described = describeError(error);
      fallBack(described.title, described.message);
    }
  };

  const fetchSlice = async (
    from: BundleSource,
    bundle: BundleManifest,
    token: number,
    signal: AbortSignal,
    started: number,
  ) => {
    setSlice({ status: "loading", loaded: 0, total: bundle.files.slice.bytes });
    try {
      const loaded = await loadSlice(
        from,
        bundle,
        (bytes, total) => {
          if (token === generation) setSlice({ status: "loading", loaded: bytes, total });
        },
        signal,
      );
      if (token !== generation) return;
      setSlice({ status: "ready", file: loaded.file, compressed: loaded.compressed });
      setTimings((value) => ({ ...value, sliceMs: Math.round(performance.now() - started) }));
    } catch (error) {
      if (token !== generation || signal.aborted) return;
      setSlice({ status: "error", ...describeError(error) });
    }
  };

  // ---- Opening an index alone ------------------------------------------------

  const openIndex = async (next: IndexSource) => {
    const { token, signal } = reset();
    const started = performance.now();
    const current = () => token === generation;
    setSource(undefined);
    setSourceLabel(next.kind === "url" ? next.url : next.file.name);
    setPhase("manifest");
    setIndex({ status: "opening" });
    try {
      const handle = await IndexHandle.open(next, signal);
      if (!current()) {
        handle.close();
        return;
      }
      setIndex({ status: "ready", handle });
      setPhase("digest");
      const overview = await loadIndexOverview(handle, signal);
      if (!current()) return;
      batch(() => {
        setIndexOverview(overview);
        setDigest(overview.digest);
        setPhase("ready");
        setTimings({ overviewMs: Math.round(performance.now() - started) });
      });
    } catch (error) {
      if (!current() || signal.aborted) return;
      setIndex({ status: "none" });
      setProblem(describeError(error));
      setPhase("error");
    }
  };

  const resolveUrl = (value: string, what: string) => {
    try {
      return new URL(value, window.location.href).toString();
    } catch {
      reset();
      setProblem({ title: `Invalid ${what} URL`, message: `“${value}” is not a URL.` });
      setPhase("error");
      return undefined;
    }
  };

  const openParam = (kind: "bundle" | "index", value: string, force = false) => {
    const url = resolveUrl(value, kind);
    if (!url) return;
    const key = `${kind}:${url}`;
    if (key === loadedUrl && !force) return;
    loadedUrl = key;
    if (kind === "index") void openIndex({ kind: "url", url });
    else void open(urlBundleSource(url));
  };
  createEffect(
    on(
      () => [params.bundle, params.index] as const,
      ([bundle, indexUrl]) => {
        if (indexUrl) openParam("index", indexUrl);
        else if (bundle) openParam("bundle", bundle);
      },
    ),
  );

  const openLocal = (files: File[]) => {
    loadedUrl = undefined;
    if (params.bundle || params.index) setParams({ bundle: undefined, index: undefined });
    const hasManifest = files.some((file) => file.name.toLowerCase().replace(/\.gz$/, "") === "bundle.json");
    const indexFile = files.find((file) => isIndexName(file.name));
    if (indexFile && !hasManifest) void openIndex({ kind: "file", file: indexFile });
    else void open(localBundleSource(files));
  };

  const openUrl = (url: string) => {
    const kind = isIndexName(url) ? "index" : "bundle";
    const current = kind === "index" ? params.index : params.bundle;
    // Opening the URL already in the address bar again reloads it.
    if (current === url) openParam(kind, url, true);
    else setParams(kind === "index" ? { index: url, bundle: undefined } : { bundle: url, index: undefined });
  };

  // ---- Derived views ---------------------------------------------------------

  const indexHandle = () => {
    const current = index();
    return current.status === "ready" ? current.handle : undefined;
  };
  /** Drilling in reads the index when there is one. */
  const indexBacked = () => indexHandle() != null && indexOverview() != null;
  const cycleFrequency = () =>
    digest()?.capture.cycle_frequency ?? manifest()?.cycle_frequency ?? indexHandle()?.manifest.cycle_frequency;

  const windows = createMemo(() => windowViews(manifest()?.windows ?? digest()?.windows ?? []));
  const indexSeries = createMemo(() => {
    const overview = indexOverview();
    const handle = indexHandle();
    return overview && handle ? indexFrameSeries(overview.frames, handle.manifest.cycle_frequency, digest()) : undefined;
  });
  const originCycle = () => digest()?.range.start_cycle ?? indexSeries()?.originCycle ?? 0;
  const secondsAt = (cycle: number) => {
    const frequency = cycleFrequency() ?? 0;
    return frequency > 0 ? (cycle - originCycle()) / frequency : 0;
  };
  const cycleAt = (seconds: number) => Math.round(originCycle() + seconds * (cycleFrequency() ?? 0));
  const chartWindows = createMemo((): ChartWindow[] =>
    windows().map((window) => ({ ...window, t0: secondsAt(window.startCycle), t1: secondsAt(window.endCycle) })),
  );
  const chartRegimes = createMemo((): ChartRegime[] => {
    const loaded = digest();
    if (!loaded) return [];
    return loaded.regimes.regimes.map((regime) => ({
      index: regime.index,
      t0: secondsAt(regime.start_cycle),
      t1: secondsAt(regime.end_cycle),
      label: `R${regime.index + 1} · ${regime.frame_time.p50_ms.toFixed(1)} ms median · ${regime.variability}`,
      shortLabels: [`R${regime.index + 1} · ${regime.frame_time.p50_ms.toFixed(0)} ms`, `R${regime.index + 1}`],
      variable: regime.variability === "variable",
    }));
  });
  /** The index frame table when there is one (every frame), else the digest's frames. */
  const series = createMemo(() => {
    const fromIndex = indexSeries();
    if (fromIndex) return fromIndex.points;
    const loaded = digest();
    return loaded ? frameSeries(loaded) : [];
  });
  const rangeSeconds = () => {
    const loaded = digest();
    if (loaded) return loaded.range.duration_ms / 1000;
    return indexSeries()?.rangeSeconds ?? 0;
  };
  const chartHighlight = createMemo(() => {
    const look = highlight();
    return look ? { t0: secondsAt(look.startCycle), t1: secondsAt(look.endCycle) } : undefined;
  });

  // ---- Drilling in -----------------------------------------------------------

  const openWorkspace = () => {
    setView("workspace");
    if (indexBacked() || slice().status === "ready") setWorkspaceOpened(true);
    window.scrollTo({ top: 0 });
  };

  /** Index-backed: open any range at full detail. */
  const openRange = (next: Omit<WorkspaceFocus, "nonce">) => {
    batch(() => {
      setRangeFocus({ ...next, nonce: ++focusNonce });
      openWorkspace();
    });
  };

  const drillIn = (windowIndex: number) => {
    const window = windows()[windowIndex];
    // While the bundle's index opens, aim the index workspace at the window;
    // if the index fails, the slice workspace opens the same window.
    if (window && (indexBacked() || index().status === "opening")) {
      setFocus((previous) => ({ index: windowIndex, nonce: (previous?.nonce ?? 0) + 1 }));
      openRange({
        startCycle: window.startCycle,
        endCycle: window.endCycle,
        label: `${window.label} · ${window.headline}`,
      });
      return;
    }
    batch(() => {
      setFocus((previous) => ({ index: windowIndex, nonce: (previous?.nonce ?? 0) + 1 }));
      openWorkspace();
    });
  };

  const frameAt = (point: FrameSeriesPoint) => indexSeries()?.frames[point.frame];
  const openFrame = (point: FrameSeriesPoint) => {
    const frame = frameAt(point);
    if (!frame) return;
    openRange({
      startCycle: frame.begin_cycle,
      endCycle: frame.end_cycle,
      label: `Game frame ${frame.frame_number} · ${point.ms.toFixed(2)} ms at ${point.t.toFixed(2)} s`,
    });
  };
  const openSeconds = (t0: number, t1: number) => {
    openRange({
      startCycle: cycleAt(t0),
      endCycle: Math.max(cycleAt(t0) + 1, cycleAt(t1)),
      label: `${t0.toFixed(2)} s to ${t1.toFixed(2)} s (${((t1 - t0) * 1000).toFixed(0)} ms)`,
    });
  };
  const openBookmark = (cycle: number) => {
    const frame = indexSeries()?.frames.find((candidate) => candidate.begin_cycle <= cycle && cycle < candidate.end_cycle);
    if (frame) {
      openRange({
        startCycle: frame.begin_cycle,
        endCycle: frame.end_cycle,
        label: `Game frame ${frame.frame_number}, which holds the bookmark at ${secondsAt(cycle).toFixed(3)} s`,
      });
    } else {
      const frequency = cycleFrequency() ?? 0;
      const half = frequency > 0 ? Math.round(frequency * 0.05) : 1_000_000;
      openRange({ startCycle: Math.max(0, cycle - half), endCycle: cycle + half, label: `Around the bookmark at ${secondsAt(cycle).toFixed(3)} s` });
    }
  };

  const lookBlocked = (look: FindingLook): string | undefined => {
    if (indexBacked()) return undefined;
    if (index().status === "opening") return "Opening the index…";
    const kept = windows();
    const limited = clampToWindow(kept, look.startCycle, look.endCycle);
    if (limited && !limited.clamped) return undefined;
    return "This window was not kept in the slice. Open the run's index (.utidx) to look anywhere in the run.";
  };
  const lookAt = (look: FindingLook) => {
    if (indexBacked()) {
      openRange({ startCycle: look.startCycle, endCycle: look.endCycle, scopes: look.scopes, label: look.label });
      return;
    }
    const limited = clampToWindow(windows(), look.startCycle, look.endCycle);
    if (limited) drillIn(limited.window.index);
  };

  createEffect(() => {
    if (view() === "workspace" && (indexBacked() || slice().status === "ready")) setWorkspaceOpened(true);
  });
  const slicePercent = () => {
    const state = slice();
    return state.status === "loading" && state.total
      ? Math.max(0.1, Math.min(100, (state.loaded / state.total) * 100))
      : undefined;
  };
  const retrySlice = () => {
    const from = source();
    const bundle = manifest();
    if (!from || !bundle || !abort) return;
    void fetchSlice(from, bundle, generation, abort.signal, performance.now());
  };

  const sliceFile = () => {
    const state = slice();
    return state.status === "ready" ? state.file : undefined;
  };
  const workspaceSlice = createMemo(() => {
    const bundle = manifest();
    if (!bundle) return undefined;
    return {
      windows: windows(),
      keptMs: bundle.slice.kept_ms,
      rangeMs: bundle.range.duration_ms,
      sourceName: bundle.source.file_name,
    };
  });
  const workspaceIndex = createMemo(() => {
    const handle = indexHandle();
    const overview = indexOverview();
    return handle && overview
      ? {
          handle,
          frames: frameSummaries(overview.frames, handle.manifest.cycle_frequency),
          originCycle: originCycle(),
        }
      : undefined;
  });

  const sliceStatus = () => {
    const state = slice();
    switch (state.status) {
      case "idle":
        return "Slice not loaded";
      case "loading":
        return state.total
          ? `Slice ${Math.min(100, Math.round((state.loaded / state.total) * 100))}% of ${formatBytes(state.total)}`
          : `Slice ${formatBytes(state.loaded)}…`;
      case "ready":
        return `Slice verified · ${formatBytes(state.file.size)}${state.compressed ? " (was gzipped)" : ""}`;
      case "error":
        return "Slice unavailable";
    }
  };
  const sourceStatus = () => {
    const current = index();
    if (current.status === "opening") return { text: "Opening index…", state: "loading" };
    if (current.status === "ready") {
      const overview = indexOverview();
      return {
        text: `Index ${formatBytes(current.handle.size)} · overview read ${overview ? ioSummary(overview.io) : "…"}`,
        state: "ready",
      };
    }
    if (current.status === "error") return { text: `Index unavailable · ${sliceStatus()}`, state: "error" };
    if (!manifest()) return undefined;
    return { text: sliceStatus(), state: slice().status };
  };
  const title = () =>
    manifest()?.source.file_name ?? indexHandle()?.manifest.source.name ?? (phase() === "empty" ? undefined : sourceLabel());
  const eyebrow = () => (manifest() ? "Run bundle" : index().status !== "none" ? "Capture index" : "Run bundle");

  return (
    <>
      <section
        class="page page-wide insights-workspace run-view"
        style={{ display: view() === "overview" ? undefined : "none" }}
        aria-label="Run overview"
      >
        <header class="workspace-sessionbar">
          <div class="workspace-session-title">
            <span class="workspace-app-icon" aria-hidden="true">
              ▤
            </span>
            <div>
              <p class="eyebrow">{eyebrow()}</p>
              <h1>{title() ?? "Open a run bundle or capture index"}</h1>
            </div>
            <Show when={phase() === "ready"}>
              <span class="session-ready" data-run-overview-ready>
                Overview ready
              </span>
            </Show>
          </div>
          <div class="workspace-session-actions">
            <Show when={timings().overviewMs != null}>
              <span class="workspace-load-time" data-run-timing>
                Overview {((timings().overviewMs ?? 0) / 1000).toFixed(2)} s
                <Show when={timings().sliceMs != null}>
                  {" "}· slice {((timings().sliceMs ?? 0) / 1000).toFixed(2)} s
                </Show>
              </span>
            </Show>
            <Show when={sourceStatus()}>
              {(status) => (
                <span
                  class="run-slice-status"
                  classList={{ ready: status().state === "ready", failed: status().state === "error" }}
                  data-slice-status={manifest() && index().status === "none" ? slice().status : undefined}
                  data-index-status={index().status !== "none" ? index().status : undefined}
                >
                  {status().text}
                </span>
              )}
            </Show>
            <Show when={phase() !== "empty"}>
              <BundlePicker compact onFiles={openLocal} onUrl={openUrl} />
            </Show>
          </div>
        </header>

        <Show when={problem()}>
          {(current) => (
            <div class="banner error run-problem" role="alert" data-run-error>
              <strong>{current().title}</strong>
              <p>{current().message}</p>
            </div>
          )}
        </Show>
        <Show when={index().status === "error" ? (index() as Extract<IndexState, { status: "error" }>) : undefined}>
          {(current) => (
            <div class="banner run-problem" role="status" data-index-error>
              <strong>{current().title}</strong>
              <p>{current().message}</p>
            </div>
          )}
        </Show>

        <Switch>
          <Match when={phase() === "empty" || (phase() === "error" && !manifest() && !indexOverview())}>
            <section class="run-welcome">
              <div class="welcome-copy">
                <p class="eyebrow">Daily benchmark runs</p>
                <h2>Read the whole run, then drill into any frame.</h2>
                <p>
                  Open a capture index (<code>.utidx</code>, written by{" "}
                  <code>uasset utrace index build</code>): the overview and every frame are read
                  from it by byte ranges, without downloading the capture or the whole index. Or
                  open a run bundle (<code>uasset utrace bundle</code>): a manifest, a digest of the
                  whole run, and a slice that keeps a few windows at full detail.
                </p>
                <p class="muted">
                  Link with <code>/utrace/run?index=&lt;url of .utidx&gt;</code> (the server must
                  answer HTTP range requests) or <code>/utrace/run?bundle=&lt;url of bundle.json&gt;</code>.
                </p>
              </div>
              <BundlePicker onFiles={openLocal} onUrl={openUrl} initialUrl={params.index ?? params.bundle} />
            </section>
          </Match>
          <Match when={phase() === "manifest" || phase() === "digest"}>
            <section class="workspace-progress" role="status" aria-live="polite">
              <div>
                <strong>
                  {index().status !== "none" && !manifest()
                    ? phase() === "manifest"
                      ? "Opening the index"
                      : "Reading frames, digest and bookmarks"
                    : phase() === "manifest"
                      ? "Reading bundle manifest"
                      : "Reading run digest"}
                </strong>
                <span class="muted">{sourceLabel()}</span>
              </div>
              <progress max={100} />
            </section>
          </Match>
        </Switch>

        <Show when={phase() === "ready" && (digest() || indexOverview())}>
          <RunOverview
            manifest={manifest()}
            digest={digest()}
            indexHandle={indexHandle()}
            indexOverview={indexOverview()}
            indexBacked={indexBacked()}
            series={series()}
            rangeSeconds={rangeSeconds()}
            chartRegimes={chartRegimes()}
            chartWindows={chartWindows()}
            highlight={chartHighlight()}
            slice={slice()}
            tab={tab()}
            onTab={setTab}
            onOpenWindow={drillIn}
            onOpenFrame={openFrame}
            onOpenSeconds={openSeconds}
            onOpenBookmark={openBookmark}
            secondsAt={secondsAt}
            onRetrySlice={retrySlice}
            lookBlocked={lookBlocked}
            onLook={lookAt}
            onHoverLook={setHighlight}
          />
        </Show>
      </section>

      <Show when={view() === "workspace" && !workspaceOpened()}>
        <section class="page page-wide insights-workspace run-view" aria-label="Slice loading">
          <header class="workspace-sessionbar">
            <div class="workspace-session-title">
              <div>
                <p class="eyebrow">Run bundle slice</p>
                <h1>{manifest()?.source.file_name}</h1>
              </div>
            </div>
            <div class="workspace-session-actions">
              <button class="btn ghost compact" onClick={() => setView("overview")}>
                ← Run overview
              </button>
            </div>
          </header>
          <Switch>
            <Match when={slice().status === "error"}>
              <div class="banner error run-problem" role="alert" data-slice-error>
                <strong>{(slice() as { title: string }).title}</strong>
                <p>{(slice() as { message: string }).message}</p>
                <button class="btn compact" onClick={retrySlice}>
                  Retry slice
                </button>
              </div>
            </Match>
            <Match when={true}>
              <section class="workspace-progress" role="status" aria-live="polite">
                <div>
                  <strong>
                    {index().status === "opening" ? "Opening the index" : "Downloading and verifying the slice"}
                  </strong>
                  <span>{index().status === "opening" ? "" : sliceStatus()}</span>
                </div>
                <Show when={slicePercent()} keyed fallback={<progress max={100} />}>
                  {(percent) => <progress max={100} value={percent} />}
                </Show>
              </section>
            </Match>
          </Switch>
        </section>
      </Show>

      <Show when={workspaceOpened() && workspaceIndex()} keyed>
        {(indexed) => (
          <div style={{ display: view() === "workspace" ? undefined : "none" }} data-run-workspace data-index-workspace>
            <TimingWorkspace
              index={indexed}
              focusRange={rangeFocus()}
              eyebrow={manifest() ? "Run bundle · capture index" : "Capture index"}
              title={title()}
              headerActions={
                <button class="btn ghost compact" onClick={() => setView("overview")}>
                  ← Run overview
                </button>
              }
            />
          </div>
        )}
      </Show>

      <Show when={workspaceOpened() && !workspaceIndex() && sliceFile()} keyed>
        {(file) => (
          <div style={{ display: view() === "workspace" ? undefined : "none" }} data-run-workspace>
            <TimingWorkspace
              source={file}
              slice={workspaceSlice()}
              focusWindow={focus()}
              eyebrow="Run bundle slice"
              title={manifest()?.source.file_name}
              headerActions={
                <button class="btn ghost compact" onClick={() => setView("overview")}>
                  ← Run overview
                </button>
              }
            />
          </div>
        )}
      </Show>
    </>
  );
}

function RunOverview(props: {
  manifest?: BundleManifest;
  digest?: TraceDigest;
  indexHandle?: IndexHandle;
  indexOverview?: IndexOverview;
  indexBacked: boolean;
  series: FrameSeriesPoint[];
  rangeSeconds: number;
  chartRegimes: ChartRegime[];
  chartWindows: ChartWindow[];
  highlight?: { t0: number; t1: number };
  slice: SliceState;
  tab: OverviewTab;
  onTab: (tab: OverviewTab) => void;
  onOpenWindow: (index: number) => void;
  onOpenFrame: (point: FrameSeriesPoint) => void;
  onOpenSeconds: (t0: number, t1: number) => void;
  onOpenBookmark: (cycle: number) => void;
  secondsAt: (cycle: number) => number;
  onRetrySlice: () => void;
  lookBlocked: (look: FindingLook) => string | undefined;
  onLook: (look: FindingLook) => void;
  onHoverLook: (look: FindingLook | undefined) => void;
}) {
  // Without a digest, the frame table gives the statistics.
  const stats = createMemo(() => {
    const fromDigest = props.digest?.frames.stats;
    if (fromDigest) return fromDigest;
    const points = props.series;
    if (!points.length) return undefined;
    const values = points.map((point) => point.ms);
    return {
      p50_ms: percentileMs(points, 0.5)!,
      p95_ms: percentileMs(points, 0.95)!,
      p99_ms: percentileMs(points, 0.99)!,
      mean_ms: values.reduce((sum, value) => sum + value, 0) / values.length,
      max_ms: Math.max(...values),
      min_ms: Math.min(...values),
    };
  });
  const frameCount = () => props.digest?.frames.count ?? props.series.length;
  const worstPoint = createMemo(() =>
    props.series.reduce<FrameSeriesPoint | undefined>((worst, point) => (!worst || point.ms > worst.ms ? point : worst), undefined),
  );
  const tabs = () => TABS.filter((item) => props.digest || !item.needsDigest);
  const currentTab = () => (props.digest || props.tab === "capture" ? props.tab : "capture");
  const sliceUsable = () => props.indexBacked || props.slice.status !== "error";
  return (
    <div class="run-overview" data-run-overview>
      <section class="run-summary" aria-label="Run summary">
        <div class="stat">
          <span class="stat-label">Range</span>
          <span class="stat-value">{props.rangeSeconds.toFixed(2)} s</span>
          <span class="stat-hint">{frameCount().toLocaleString()} Game frames</span>
        </div>
        <div class="stat">
          <span class="stat-label">Median frame</span>
          <span class="stat-value">{stats() ? `${stats()!.p50_ms.toFixed(2)} ms` : "—"}</span>
          <span class="stat-hint">mean {stats() ? `${stats()!.mean_ms.toFixed(2)} ms` : "—"}</span>
        </div>
        <div class="stat">
          <span class="stat-label">p95 / p99</span>
          <span class="stat-value">
            {stats() ? `${stats()!.p95_ms.toFixed(1)} / ${stats()!.p99_ms.toFixed(1)}` : "—"}
          </span>
          <span class="stat-hint">ms</span>
        </div>
        <div class="stat">
          <span class="stat-label">Worst frame</span>
          <span class="stat-value">{stats() ? `${stats()!.max_ms.toFixed(2)} ms` : "—"}</span>
          <Show
            when={props.indexBacked && worstPoint()}
            fallback={<span class="stat-hint">best {stats() ? `${stats()!.min_ms.toFixed(2)} ms` : "—"}</span>}
          >
            {(point) => (
              <button
                type="button"
                class="btn compact stat-action"
                data-open-worst-frame
                onClick={() => props.onOpenFrame(point())}
              >
                Open it at {point().t.toFixed(2)} s ↗
              </button>
            )}
          </Show>
        </div>
        <div class="stat">
          <span class="stat-label">Regimes</span>
          <span class="stat-value">{props.digest ? props.digest.regimes.regimes.length : "—"}</span>
          <span class="stat-hint">
            {props.indexBacked
              ? `${props.digest?.findings.findings.length ?? 0} findings`
              : `${props.chartWindows.length} slice windows`}
          </span>
        </div>
      </section>

      <section class="run-section" aria-label="Frame time">
        <div class="workspace-panel-heading">
          <h2>Frame time</h2>
          <span class="muted">
            {props.indexBacked
              ? `Every Game frame from the index frame table${props.digest ? " · shaded bands are regimes · W bands are the digest's windows" : ""}`
              : "Whole analysis range from the digest · shaded bands are regimes · amber bands are the slice windows"}
          </span>
        </div>
        <DigestFrameChart
          points={props.series}
          rangeSeconds={props.rangeSeconds}
          regimes={props.chartRegimes}
          windows={props.chartWindows}
          p95Ms={stats()?.p95_ms}
          onSelectWindow={props.onOpenWindow}
          onSelectFrame={props.indexBacked ? props.onOpenFrame : undefined}
          onSelectRange={props.indexBacked ? props.onOpenSeconds : undefined}
          highlight={props.highlight}
        />
      </section>

      <Show when={props.indexOverview?.digestProblem}>
        <p class="workspace-notice run-section" role="status" data-digest-problem>
          {props.indexOverview!.digestProblem}
        </p>
      </Show>

      <Show when={props.digest}>
        {(loaded) => (
          <FindingsPanel
            digest={loaded()}
            lookBlocked={props.lookBlocked}
            onLook={props.onLook}
            onHover={props.onHoverLook}
          />
        )}
      </Show>

      <Show when={props.chartWindows.length}>
        <section class="run-section" aria-label={props.indexBacked ? "Digest windows" : "Slice windows"}>
          <div class="workspace-panel-heading">
            <h2>{props.indexBacked ? "Digest windows" : "Slice windows"}</h2>
            <span class="muted">
              {props.indexBacked
                ? "The frames the digest picked as typical and extreme. With the index, any other frame opens too: click it in the chart."
                : "Each window runs from the chosen frame to the end of the next frame, because render and GPU work for a frame lands later."}
            </span>
          </div>
          <Show when={!props.indexBacked && props.slice.status === "error"}>
            <div class="banner error run-problem" role="alert" data-slice-error>
              <strong>{(props.slice as { title: string }).title}</strong>
              <p>
                {(props.slice as { message: string }).message} The overview above comes from the
                digest and is unaffected.
              </p>
              <button class="btn compact" onClick={props.onRetrySlice}>
                Retry slice
              </button>
            </div>
          </Show>
          <ol class="run-window-cards">
            <For each={props.chartWindows}>
              {(window) => (
                <li class="run-window-card" data-window-card={window.index}>
                  <div class="run-window-card-head">
                    <b>{window.label}</b>
                    <span>{window.headline}</span>
                  </div>
                  <ul>
                    <For each={window.reasons}>{(reason) => <li>{reason}</li>}</For>
                  </ul>
                  <p class="muted">
                    at {window.t0.toFixed(2)} s · {window.durationMs.toFixed(1)} ms
                    {window.includesFollowingFrame ? "" : " · last frame of the capture, no following frame"}
                  </p>
                  <button
                    class="btn compact primary"
                    disabled={!sliceUsable()}
                    onClick={() => props.onOpenWindow(window.index)}
                  >
                    Open {window.label} in workspace
                  </button>
                </li>
              )}
            </For>
          </ol>
        </section>
      </Show>

      <Show when={props.indexOverview?.bookmarks?.bookmark_count}>
        <BookmarkList
          bookmarks={props.indexOverview!.bookmarks!}
          secondsAt={props.secondsAt}
          onOpen={props.onOpenBookmark}
        />
      </Show>

      <section class="workspace-details run-details" aria-label="Run details">
        <nav class="workspace-detail-tabs" aria-label="Run sections">
          <For each={tabs()}>
            {(item) => (
              <button
                type="button"
                classList={{ active: currentTab() === item.id }}
                aria-pressed={currentTab() === item.id}
                onClick={() => props.onTab(item.id)}
              >
                {item.id === "capture" ? (props.manifest ? "Capture & slice" : "Capture & index") : item.label}
              </button>
            )}
          </For>
        </nav>
        <div class="workspace-detail-body">
          <Switch>
            <Match when={currentTab() === "timers" && props.digest}>
              <RunTimerTables digest={props.digest!} />
            </Match>
            <Match when={currentTab() === "trees" && props.digest}>
              <RunCallTrees digest={props.digest!} />
            </Match>
            <Match when={currentTab() === "regimes" && props.digest}>
              <RegimeTable digest={props.digest!} />
            </Match>
            <Match when={currentTab() === "workers" && props.digest}>
              <WorkerPanel digest={props.digest!} />
            </Match>
            <Match when={currentTab() === "annotations" && props.digest}>
              <AnnotationsSummary digest={props.digest!} />
            </Match>
            <Match when={currentTab() === "capture"}>
              <Show when={props.manifest && props.digest}>
                <CaptureInfoPanel digest={props.digest!} manifest={props.manifest!} windows={props.chartWindows} />
              </Show>
              <Show when={props.indexHandle}>{(handle) => <IndexInfoPanel handle={handle()} />}</Show>
            </Match>
          </Switch>
        </div>
      </section>
    </div>
  );
}
