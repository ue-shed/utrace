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
import { TimingWorkspace } from "../components/utrace/TimingWorkspace";
import "../components/utrace/workspace.css";
import "../components/utrace/run/run-view.css";
import { BundlePicker } from "../components/utrace/run/BundlePicker";
import { DigestFrameChart, type ChartRegime, type ChartWindow } from "../components/utrace/run/DigestFrameChart";
import { RunCallTrees } from "../components/utrace/run/RunCallTrees";
import { AnnotationsSummary, CaptureInfoPanel, RegimeTable, WorkerPanel } from "../components/utrace/run/RunPanels";
import { RunTimerTables } from "../components/utrace/run/RunTimerTables";
import { formatBytes } from "../lib/format";
import type { TraceDigest } from "../lib/run-bundle/digest";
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
import { frameSeries, secondsFromRangeStart, windowViews } from "../lib/run-bundle/view";

type OverviewTab = "regimes" | "timers" | "trees" | "workers" | "annotations" | "capture";

type SliceState =
  | { status: "idle" }
  | { status: "loading"; loaded: number; total?: number }
  | { status: "ready"; file: File; compressed: boolean }
  | { status: "error"; title: string; message: string };

type Problem = { title: string; message: string };

const TABS: { id: OverviewTab; label: string }[] = [
  { id: "timers", label: "Timers" },
  { id: "trees", label: "Call trees" },
  { id: "regimes", label: "Regimes" },
  { id: "workers", label: "Workers" },
  { id: "annotations", label: "Logs & bookmarks" },
  { id: "capture", label: "Capture & slice" },
];

function describeError(error: unknown): Problem {
  return {
    title: problemTitle(error),
    message: error instanceof Error ? error.message : String(error),
  };
}

export default function UtraceRunPage() {
  const [params, setParams] = useSearchParams<{ bundle?: string }>();
  const [source, setSource] = createSignal<BundleSource>();
  const [manifest, setManifest] = createSignal<BundleManifest>();
  const [digest, setDigest] = createSignal<TraceDigest>();
  const [phase, setPhase] = createSignal<"empty" | "manifest" | "digest" | "ready" | "error">("empty");
  const [problem, setProblem] = createSignal<Problem>();
  const [slice, setSlice] = createSignal<SliceState>({ status: "idle" });
  const [view, setView] = createSignal<"overview" | "workspace">("overview");
  const [workspaceOpened, setWorkspaceOpened] = createSignal(false);
  const [focus, setFocus] = createSignal<{ index: number; nonce: number }>();
  const [tab, setTab] = createSignal<OverviewTab>("timers");
  const [timings, setTimings] = createSignal<{ overviewMs?: number; sliceMs?: number }>({});
  let generation = 0;
  let abort: AbortController | null = null;
  let loadedUrl: string | undefined;

  onCleanup(() => abort?.abort());

  const reset = () => {
    abort?.abort();
    abort = new AbortController();
    generation += 1;
    setManifest(undefined);
    setDigest(undefined);
    setProblem(undefined);
    setSlice({ status: "idle" });
    setView("overview");
    setWorkspaceOpened(false);
    setFocus(undefined);
    setTimings({});
    return { token: generation, signal: abort.signal };
  };

  const open = async (next: BundleSource) => {
    const { token, signal } = reset();
    const started = performance.now();
    const current = () => token === generation;
    setSource(next);
    setPhase("manifest");
    try {
      const loadedManifest = await loadManifest(next, signal);
      if (!current()) return;
      setManifest(loadedManifest);
      setPhase("digest");
      // The slice is fetched alongside the digest so drilling in is quick;
      // the overview never waits for it.
      void fetchSlice(next, loadedManifest, token, signal, started);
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

  const openParam = (bundle: string, force = false) => {
    let url: string;
    try {
      url = new URL(bundle, window.location.href).toString();
    } catch {
      reset();
      setProblem({ title: "Invalid bundle URL", message: `“${bundle}” is not a URL.` });
      setPhase("error");
      return;
    }
    if (url === loadedUrl && !force) return;
    loadedUrl = url;
    void open(urlBundleSource(url));
  };
  createEffect(
    on(
      () => params.bundle,
      (bundle) => {
        if (bundle) openParam(bundle);
      },
    ),
  );

  const openLocal = (files: File[]) => {
    loadedUrl = undefined;
    if (params.bundle) setParams({ bundle: undefined });
    void open(localBundleSource(files));
  };

  const openUrl = (url: string) => {
    // Opening the URL already in the address bar again reloads it.
    if (params.bundle === url) openParam(url, true);
    else setParams({ bundle: url });
  };

  const windows = createMemo(() => windowViews(manifest()?.windows ?? []));
  const chartWindows = createMemo((): ChartWindow[] => {
    const loaded = digest();
    if (!loaded) return [];
    return windows().map((window) => ({
      ...window,
      t0: secondsFromRangeStart(loaded, window.startCycle),
      t1: secondsFromRangeStart(loaded, window.endCycle),
    }));
  });
  const chartRegimes = createMemo((): ChartRegime[] => {
    const loaded = digest();
    if (!loaded) return [];
    return loaded.regimes.regimes.map((regime) => ({
      index: regime.index,
      t0: secondsFromRangeStart(loaded, regime.start_cycle),
      t1: secondsFromRangeStart(loaded, regime.end_cycle),
      label: `R${regime.index + 1} · ${regime.frame_time.p50_ms.toFixed(1)} ms median · ${regime.variability}`,
      shortLabels: [`R${regime.index + 1} · ${regime.frame_time.p50_ms.toFixed(0)} ms`, `R${regime.index + 1}`],
      variable: regime.variability === "variable",
    }));
  });
  const series = createMemo(() => {
    const loaded = digest();
    return loaded ? frameSeries(loaded) : [];
  });

  const drillIn = (index: number) => {
    batch(() => {
      setFocus((previous) => ({ index, nonce: (previous?.nonce ?? 0) + 1 }));
      setView("workspace");
      if (slice().status === "ready") setWorkspaceOpened(true);
    });
    window.scrollTo({ top: 0 });
  };
  const slicePercent = () => {
    const state = slice();
    return state.status === "loading" && state.total
      ? Math.max(0.1, Math.min(100, (state.loaded / state.total) * 100))
      : undefined;
  };
  createEffect(() => {
    if (view() === "workspace" && slice().status === "ready") setWorkspaceOpened(true);
  });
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
              <p class="eyebrow">Run bundle</p>
              <h1>{manifest()?.source.file_name ?? "Open a run bundle"}</h1>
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
            <Show when={manifest()}>
              <span
                class="run-slice-status"
                classList={{
                  ready: slice().status === "ready",
                  failed: slice().status === "error",
                }}
                data-slice-status={slice().status}
              >
                {sliceStatus()}
              </span>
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

        <Switch>
          <Match when={phase() === "empty" || (phase() === "error" && !manifest())}>
            <section class="run-welcome">
              <div class="welcome-copy">
                <p class="eyebrow">Daily benchmark runs</p>
                <h2>Read the whole run, then drill into the slices.</h2>
                <p>
                  A run bundle is what <code>uasset utrace bundle</code> writes: a
                  manifest (<code>bundle.json</code>), a digest of the whole run,
                  and a slice that keeps a few windows at full detail. Files may be
                  gzipped. Open one by URL, or choose the three files or their
                  folder.
                </p>
                <p class="muted">
                  Link to a bundle with <code>/utrace/run?bundle=&lt;url of bundle.json&gt;</code>;
                  the other files are fetched next to it.
                </p>
              </div>
              <BundlePicker onFiles={openLocal} onUrl={openUrl} initialUrl={params.bundle} />
            </section>
          </Match>
          <Match when={phase() === "manifest" || phase() === "digest"}>
            <section class="workspace-progress" role="status" aria-live="polite">
              <div>
                <strong>{phase() === "manifest" ? "Reading bundle manifest" : "Reading run digest"}</strong>
                <span class="muted">{source()?.label}</span>
              </div>
              <progress max={100} />
            </section>
          </Match>
        </Switch>

        <Show when={manifest() && digest()}>
          <RunOverview
            manifest={manifest()!}
            digest={digest()!}
            series={series()}
            chartRegimes={chartRegimes()}
            chartWindows={chartWindows()}
            slice={slice()}
            tab={tab()}
            onTab={setTab}
            onOpenWindow={drillIn}
            onRetrySlice={retrySlice}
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
                  <strong>Downloading and verifying the slice</strong>
                  <span>{sliceStatus()}</span>
                </div>
                <Show when={slicePercent()} keyed fallback={<progress max={100} />}>
                  {(percent) => <progress max={100} value={percent} />}
                </Show>
              </section>
            </Match>
          </Switch>
        </section>
      </Show>

      <Show when={workspaceOpened() && sliceFile()} keyed>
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
  manifest: BundleManifest;
  digest: TraceDigest;
  series: ReturnType<typeof frameSeries>;
  chartRegimes: ChartRegime[];
  chartWindows: ChartWindow[];
  slice: SliceState;
  tab: OverviewTab;
  onTab: (tab: OverviewTab) => void;
  onOpenWindow: (index: number) => void;
  onRetrySlice: () => void;
}) {
  const stats = () => props.digest.frames.stats;
  const range = () => props.digest.range;
  return (
    <div class="run-overview" data-run-overview>
      <section class="run-summary" aria-label="Run summary">
        <div class="stat">
          <span class="stat-label">Range</span>
          <span class="stat-value">{(range().duration_ms / 1000).toFixed(2)} s</span>
          <span class="stat-hint">{props.digest.frames.count.toLocaleString()} Game frames</span>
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
          <span class="stat-hint">best {stats() ? `${stats()!.min_ms.toFixed(2)} ms` : "—"}</span>
        </div>
        <div class="stat">
          <span class="stat-label">Regimes</span>
          <span class="stat-value">{props.digest.regimes.regimes.length}</span>
          <span class="stat-hint">{props.chartWindows.length} slice windows</span>
        </div>
      </section>

      <section class="run-section" aria-label="Frame time">
        <div class="workspace-panel-heading">
          <h2>Frame time</h2>
          <span class="muted">
            Whole analysis range from the digest · shaded bands are regimes · amber bands are the
            slice windows
          </span>
        </div>
        <DigestFrameChart
          points={props.series}
          rangeSeconds={range().duration_ms / 1000}
          regimes={props.chartRegimes}
          windows={props.chartWindows}
          p95Ms={stats()?.p95_ms}
          onSelectWindow={props.onOpenWindow}
        />
      </section>

      <section class="run-section" aria-label="Slice windows">
        <div class="workspace-panel-heading">
          <h2>Slice windows</h2>
          <span class="muted">
            Each window runs from the chosen frame to the end of the next frame, because render and
            GPU work for a frame lands later.
          </span>
        </div>
        <Show when={props.slice.status === "error"}>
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
                  disabled={props.slice.status === "error"}
                  onClick={() => props.onOpenWindow(window.index)}
                >
                  Open {window.label} in workspace
                </button>
              </li>
            )}
          </For>
        </ol>
      </section>

      <section class="workspace-details run-details" aria-label="Run details">
        <nav class="workspace-detail-tabs" aria-label="Run sections">
          <For each={TABS}>
            {(item) => (
              <button
                type="button"
                classList={{ active: props.tab === item.id }}
                aria-pressed={props.tab === item.id}
                onClick={() => props.onTab(item.id)}
              >
                {item.label}
              </button>
            )}
          </For>
        </nav>
        <div class="workspace-detail-body">
          <Switch>
            <Match when={props.tab === "timers"}>
              <RunTimerTables digest={props.digest} />
            </Match>
            <Match when={props.tab === "trees"}>
              <RunCallTrees digest={props.digest} />
            </Match>
            <Match when={props.tab === "regimes"}>
              <RegimeTable digest={props.digest} />
            </Match>
            <Match when={props.tab === "workers"}>
              <WorkerPanel digest={props.digest} />
            </Match>
            <Match when={props.tab === "annotations"}>
              <AnnotationsSummary digest={props.digest} />
            </Match>
            <Match when={props.tab === "capture"}>
              <CaptureInfoPanel digest={props.digest} manifest={props.manifest} windows={props.chartWindows} />
            </Match>
          </Switch>
        </div>
      </section>
    </div>
  );
}
