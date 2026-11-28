import { For, Show, createMemo, createSignal } from "solid-js";
import type { TraceDigest, WorkerUtilisation } from "../../../lib/run-bundle/digest";
import type { BundleManifest } from "../../../lib/run-bundle/manifest";
import {
  formatMs,
  percent,
  rangeBoundLabel,
  secondsFromRangeStart,
  type WindowView,
} from "../../../lib/run-bundle/view";
import { formatBytes } from "../../../lib/format";

export function RegimeTable(props: { digest: TraceDigest }) {
  const regimes = () => props.digest.regimes;
  return (
    <section class="panel run-panel" data-run-regimes>
      <header class="datatable-head">
        <div>
          <h2>Regimes</h2>
          <p class="muted datatable-meta">
            Stretches of similar frame time found by segmenting ln(frame time).
            Regimes tile the range, so their timer tables add up to the whole range.
            <Show when={regimes().capped}>
              {" "}The regime cap ({regimes().max_regimes}) refused a further split.
            </Show>
          </p>
        </div>
      </header>
      <div class="table-wrap">
        <table class="datatable">
          <thead>
            <tr>
              <th>Regime</th>
              <th>Starts</th>
              <th>Duration</th>
              <th>Frames</th>
              <th>Median ms</th>
              <th>Mean ms</th>
              <th>p95 ms</th>
              <th>Max ms</th>
              <th>Jitter</th>
              <th>GPU submitted ms / frame</th>
            </tr>
          </thead>
          <tbody>
            <For each={regimes().regimes}>
              {(regime) => (
                <tr>
                  <td>
                    R{regime.index + 1}{" "}
                    <span class="pill" classList={{ "status-partial": regime.variability === "variable" }}>
                      {regime.variability}
                    </span>
                  </td>
                  <td class="mono">{secondsFromRangeStart(props.digest, regime.start_cycle).toFixed(2)} s</td>
                  <td class="mono">{(regime.duration_ms / 1000).toFixed(2)} s</td>
                  <td class="mono">{regime.frame_count.toLocaleString()}</td>
                  <td class="mono">{formatMs(regime.frame_time.p50_ms, 2)}</td>
                  <td class="mono">{formatMs(regime.frame_time.mean_ms, 2)}</td>
                  <td class="mono">{formatMs(regime.frame_time.p95_ms, 2)}</td>
                  <td class="mono">{formatMs(regime.frame_time.max_ms, 2)}</td>
                  <td class="mono">{formatMs(regime.jitter, 3)}</td>
                  <td class="mono">{formatMs(regime.gpu_submitted_work_ms_per_frame, 2)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </div>
      <Show when={regimes().regimes.length === 0}>
        <p class="chart-empty">No complete frames in the range, so no regimes.</p>
      </Show>
    </section>
  );
}

function UtilisationCards(props: { span: WorkerUtilisation }) {
  return (
    <div class="stat-grid run-stat-grid">
      <div class="stat">
        <span class="stat-label">Busy cores</span>
        <span class="stat-value">{props.span.busy_cores.toFixed(2)}</span>
        <span class="stat-hint">{formatMs(props.span.busy_ms, 1)} ms busy</span>
      </div>
      <div class="stat">
        <span class="stat-label">Waiting cores</span>
        <span class="stat-value">{props.span.waiting_cores.toFixed(2)}</span>
        <span class="stat-hint">{formatMs(props.span.waiting_ms, 1)} ms waiting</span>
      </div>
      <div class="stat">
        <span class="stat-label">Looking for work</span>
        <span class="stat-value">{props.span.looking_for_work_cores.toFixed(2)}</span>
        <span class="stat-hint">{formatMs(props.span.looking_for_work_ms, 1)} ms</span>
      </div>
      <div class="stat">
        <span class="stat-label">Span</span>
        <span class="stat-value">{(props.span.duration_ms / 1000).toFixed(2)} s</span>
      </div>
    </div>
  );
}

export function WorkerPanel(props: { digest: TraceDigest }) {
  const workers = () => props.digest.workers;
  const [span, setSpan] = createSignal<number>(-1);
  const current = createMemo(() =>
    span() < 0 ? workers().range : (workers().regimes[span()] ?? workers().range),
  );
  return (
    <section class="panel run-panel" data-run-workers>
      <header class="datatable-head">
        <div>
          <h2>Worker utilisation</h2>
          <p class="muted datatable-meta">
            Self time over {workers().worker_threads.length} worker threads, as average cores.
            Waiting: {workers().waiting_rule}. Looking for work: {workers().looking_for_work_rule}.
          </p>
        </div>
        <div class="panel-head-actions">
          <label>
            Span{" "}
            <select aria-label="Worker span" value={span()} onChange={(event) => setSpan(Number(event.currentTarget.value))}>
              <option value={-1}>Whole range</option>
              <For each={workers().regimes}>
                {(_, index) => <option value={index()}>Regime {index() + 1}</option>}
              </For>
            </select>
          </label>
        </div>
      </header>
      <UtilisationCards span={current()} />
      <div class="run-two-col">
        <NamedTimes title="Top busy scopes" rows={current().top_busy_scopes} />
        <NamedTimes title="Top waiting scopes" rows={current().top_waiting_scopes} />
      </div>
    </section>
  );
}

function NamedTimes(props: { title: string; rows: { name: string; self_ms: number; cores: number }[] }) {
  return (
    <div>
      <h3 class="run-subhead">{props.title}</h3>
      <Show when={props.rows.length} fallback={<p class="chart-empty">None.</p>}>
        <div class="table-wrap">
        <table class="datatable">
          <thead>
            <tr>
              <th>Scope</th>
              <th>Self ms</th>
              <th>Cores</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.rows}>
              {(row) => (
                <tr>
                  <td>{row.name}</td>
                  <td class="mono">{formatMs(row.self_ms, 1)}</td>
                  <td class="mono">{row.cores.toFixed(3)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
        </div>
      </Show>
    </div>
  );
}

export function AnnotationsSummary(props: { digest: TraceDigest }) {
  const bookmarks = () => props.digest.annotations.bookmarks;
  const logs = () => props.digest.annotations.logs;
  return (
    <div class="run-two-col" data-run-annotations>
      <section class="panel run-panel">
        <header class="datatable-head">
          <div>
            <h2>Bookmarks</h2>
            <p class="muted datatable-meta">
              {bookmarks().in_range.toLocaleString()} in range
              {bookmarks().truncated ? `, first ${bookmarks().bookmarks.length} listed` : ""}.
            </p>
          </div>
        </header>
        <Show when={bookmarks().bookmarks.length} fallback={<p class="chart-empty">No bookmarks in range.</p>}>
          <div class="table-wrap run-table-scroll">
            <table class="datatable">
              <thead>
                <tr>
                  <th>Time</th>
                  <th>Message</th>
                </tr>
              </thead>
              <tbody>
                <For each={bookmarks().bookmarks}>
                  {(bookmark) => (
                    <tr>
                      <td class="mono">{secondsFromRangeStart(props.digest, bookmark.cycle).toFixed(3)} s</td>
                      <td>{bookmark.message}</td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        </Show>
      </section>
      <section class="panel run-panel">
        <header class="datatable-head">
          <div>
            <h2>Log messages</h2>
            <p class="muted datatable-meta">
              {logs().in_range.toLocaleString()} messages in range, grouped by log point.
              {logs().evidence.grade === "exact"
                ? " Every log point is listed."
                : ` Top ${logs().log_points.length} log points; the rest are summed below.`}
            </p>
          </div>
        </header>
        <Show when={logs().log_points.length} fallback={<p class="chart-empty">No log messages in range.</p>}>
          <div class="table-wrap run-table-scroll">
            <table class="datatable">
              <thead>
                <tr>
                  <th>Count</th>
                  <th>Verbosity</th>
                  <th>Category</th>
                  <th>Format</th>
                </tr>
              </thead>
              <tbody>
                <For each={logs().log_points}>
                  {(row) => (
                    <tr>
                      <td class="mono">{row.count.toLocaleString()}</td>
                      <td>{row.verbosity}</td>
                      <td>{row.category}</td>
                      <td class="run-log-format">{row.format}</td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
          <Show when={logs().remainder}>
            {(remainder) => (
              <p class="run-remainder">
                <b>Remainder</b>: {remainder().log_points.toLocaleString()} more log points,{" "}
                {remainder().count.toLocaleString()} messages.
              </p>
            )}
          </Show>
        </Show>
      </section>
    </div>
  );
}

export function CaptureInfoPanel(props: {
  digest: TraceDigest;
  manifest: BundleManifest;
  windows: WindowView[];
}) {
  const session = () => props.digest.capture.session;
  const decode = createMemo(() =>
    Object.entries(props.digest.decode ?? {}).filter(
      ([key, value]) => value > 0 && !key.startsWith("cpu_scope_"),
    ),
  );
  const slice = () => props.manifest.slice;
  return (
    <div class="run-two-col" data-run-capture>
      <section class="panel run-panel">
        <h2>Capture and build</h2>
        <dl class="kv">
          <Show when={session()}>
            {(info) => (
              <>
                <dt>Project</dt>
                <dd>{info().project_name || info().app_name || "—"}</dd>
                <dt>Build</dt>
                <dd>{info().build_version || "—"}</dd>
                <dt>Branch</dt>
                <dd>{info().branch || "—"}</dd>
                <dt>Changelist</dt>
                <dd>{info().changelist || "—"}</dd>
                <dt>Configuration</dt>
                <dd>
                  {info().configuration} · {info().target_type} · {info().platform}
                </dd>
                <dt>Command line</dt>
                <dd class="run-command-line">{info().command_line.trim() || "—"}</dd>
              </>
            )}
          </Show>
          <dt>Source</dt>
          <dd>
            {props.manifest.source.file_name} · {formatBytes(props.manifest.source.bytes)}
          </dd>
          <dt>Fingerprint</dt>
          <dd class="mono">{props.manifest.source.fingerprint}</dd>
          <dt>Trace protocol</dt>
          <dd>{props.digest.capture.protocol}</dd>
          <dt>Cycle frequency</dt>
          <dd>{props.digest.capture.cycle_frequency.toLocaleString()} Hz</dd>
          <dt>Range</dt>
          <dd>
            {rangeBoundLabel(props.digest.range.start)} → {rangeBoundLabel(props.digest.range.end)} ·{" "}
            {(props.digest.range.duration_ms / 1000).toFixed(2)} s
          </dd>
          <dt>Game frames</dt>
          <dd>
            {props.digest.frames.count.toLocaleString()} in range of{" "}
            {props.digest.capture.completed_game_frames.toLocaleString()} in the capture
          </dd>
          <dt>Written by</dt>
          <dd>
            {props.manifest.tool.name} {props.manifest.tool.version}
          </dd>
        </dl>
        <Show when={decode().length}>
          <h3 class="run-subhead">Decode anomalies</h3>
          <dl class="kv">
            <For each={decode()}>
              {([key, value]) => (
                <>
                  <dt>{key.replace(/_/g, " ")}</dt>
                  <dd class="mono">{value.toLocaleString()}</dd>
                </>
              )}
            </For>
          </dl>
        </Show>
      </section>
      <section class="panel run-panel" data-run-slice-report>
        <h2>Slice</h2>
        <dl class="kv">
          <dt>Windows</dt>
          <dd>
            {props.windows.length} · {formatMs(slice().kept_ms, 1)} ms kept of{" "}
            {formatMs(props.digest.range.duration_ms, 1)} ms ({percent(slice().kept_ms, props.digest.range.duration_ms)})
          </dd>
          <dt>Slice file</dt>
          <dd>
            {formatBytes(props.manifest.files.slice.bytes)} ({percent(props.manifest.files.slice.bytes, props.manifest.source.bytes)} of the
            source)
          </dd>
          <dt>CPU scopes</dt>
          <dd>
            {slice().cpu.scopes_kept.toLocaleString()} kept · {slice().cpu.scopes_dropped.toLocaleString()} outside windows
          </dd>
          <dt>Events</dt>
          <dd>
            {slice().events_kept.toLocaleString()} kept · {slice().events_dropped.toLocaleString()} dropped
          </dd>
        </dl>
        <h3 class="run-subhead">What the slice does not preserve</h3>
        <ul class="run-notes">
          <For each={slice().not_preserved}>{(note) => <li>{note}</li>}</For>
          <Show when={slice().fallback_event_types.length}>
            <li>Kept whole (unclassified): {slice().fallback_event_types.join(", ")}</li>
          </Show>
        </ul>
      </section>
    </div>
  );
}
