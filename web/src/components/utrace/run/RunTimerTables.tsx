import type { ColumnDef } from "@tanstack/solid-table";
import { For, Show, createMemo, createSignal } from "solid-js";
import type { ThreadTimers, TraceDigest } from "../../../lib/run-bundle/digest";
import {
  formatMs,
  orderedThreads,
  percent,
  timerTable,
  timerTableView,
  type TimerMode,
  type TimerRowView,
  type TimerScope,
} from "../../../lib/run-bundle/view";
import { SortableTable } from "../SortableTable";

export function ScopeAndModeControls(props: {
  regimes: number;
  scope: TimerScope;
  onScope: (scope: TimerScope) => void;
  mode: TimerMode;
  onMode: (mode: TimerMode) => void;
  allowRange?: boolean;
}) {
  const value = () =>
    props.scope.kind === "range" ? "range" : String(props.scope.index);
  return (
    <>
      <label>
        Span{" "}
        <select
          aria-label="Timer span"
          value={value()}
          onChange={(event) => {
            const next = event.currentTarget.value;
            props.onScope(
              next === "range" ? { kind: "range" } : { kind: "regime", index: Number(next) },
            );
          }}
        >
          <Show when={props.allowRange !== false}>
            <option value="range">Whole range</option>
          </Show>
          <For each={Array.from({ length: props.regimes }, (_, index) => index)}>
            {(index) => <option value={index}>Regime {index + 1}</option>}
          </For>
        </select>
      </label>
      <div class="toggle-group" role="group" aria-label="Values">
        <button
          type="button"
          class="toggle-btn"
          classList={{ active: props.mode === "per_frame" }}
          aria-pressed={props.mode === "per_frame"}
          onClick={() => props.onMode("per_frame")}
        >
          Per frame
        </button>
        <button
          type="button"
          class="toggle-btn"
          classList={{ active: props.mode === "total" }}
          aria-pressed={props.mode === "total"}
          onClick={() => props.onMode("total")}
        >
          Total
        </button>
      </div>
    </>
  );
}

/** Per-thread scope tables from the digest, for the range or one regime. */
export function RunTimerTables(props: { digest: TraceDigest }) {
  const threads = createMemo(() => orderedThreads(props.digest.threads));
  const [threadName, setThreadName] = createSignal<string>();
  const [scope, setScope] = createSignal<TimerScope>({ kind: "range" });
  const [mode, setMode] = createSignal<TimerMode>("per_frame");
  const thread = createMemo(
    (): ThreadTimers | undefined =>
      threads().find((entry) => entry.thread === threadName()) ?? threads()[0],
  );
  const regimeCount = createMemo(() => thread()?.regimes.length ?? 0);
  const table = createMemo(() => {
    const current = thread();
    if (!current) return undefined;
    const chosen = scope();
    const raw =
      chosen.kind === "regime" && chosen.index >= current.regimes.length
        ? current.range
        : timerTable(current, chosen);
    return raw ? timerTableView(raw, mode()) : undefined;
  });
  const unit = () => (mode() === "per_frame" ? " / frame" : "");
  const columns = createMemo<ColumnDef<TimerRowView, unknown>[]>(() => [
    { accessorKey: "name", header: "Scope", cell: (info) => info.getValue<string>() },
    {
      accessorKey: "selfMs",
      header: `Self ms${unit()}`,
      cell: (info) => formatMs(info.getValue<number>()),
    },
    {
      accessorKey: "inclMs",
      header: `Incl. ms${unit()}`,
      cell: (info) => formatMs(info.getValue<number>()),
    },
    {
      accessorKey: "calls",
      header: `Calls${unit()}`,
      cell: (info) => formatMs(info.getValue<number>(), mode() === "per_frame" ? 2 : 0),
    },
    {
      accessorKey: "selfShare",
      header: "Self share",
      cell: (info) => percent(info.getValue<number>(), 1),
    },
  ]);
  return (
    <div class="run-timers" data-run-timers>
      <div class="run-controls">
        <label>
          Thread{" "}
          <select
            aria-label="Thread"
            value={thread()?.thread ?? ""}
            onChange={(event) => setThreadName(event.currentTarget.value)}
          >
            <For each={threads()}>
              {(entry) => (
                <option value={entry.thread}>
                  {entry.thread}
                  {entry.role === "other" || entry.role === "worker" ? "" : ` (${entry.role})`}
                  {entry.name_source === "capture_local_id" ? " · capture-local id" : ""}
                </option>
              )}
            </For>
          </select>
        </label>
        <ScopeAndModeControls
          regimes={regimeCount()}
          scope={scope()}
          onScope={setScope}
          mode={mode()}
          onMode={setMode}
        />
      </div>
      <Show when={thread() && table()}>
        {(view) => (
          <>
            <dl class="run-thread-summary">
              <div>
                <dt>Frames</dt>
                <dd>{view().frames.toLocaleString()}</dd>
              </div>
              <div>
                <dt>Traced{unit()}</dt>
                <dd>{formatMs(view().tracedMs)} ms</dd>
              </div>
              <div>
                <dt>Busy</dt>
                <dd>{formatMs(view().busyMs)} ms</dd>
              </div>
              <div>
                <dt>Waiting</dt>
                <dd>{formatMs(view().waitingMs)} ms</dd>
              </div>
              <div>
                <dt>Looking for work</dt>
                <dd>{formatMs(view().lookingForWorkMs)} ms</dd>
              </div>
              <div>
                <dt>Calls{unit()}</dt>
                <dd>{formatMs(view().callsTotal, 2)}</dd>
              </div>
            </dl>
            <Show when={view().perFrameUnavailable}>
              <p class="workspace-notice">
                This span holds no complete frames, so per-frame values are unavailable.
                Switch to totals.
              </p>
            </Show>
            <p
              class="run-evidence"
              classList={{ exact: view().exact }}
              data-evidence={view().exact ? "exact" : "bounded"}
            >
              {view().evidence}
            </p>
            <SortableTable
              title={`${thread()!.thread} timers`}
              subtitle={
                scope().kind === "range"
                  ? "Whole analysis range. Self time is exclusive; inclusive time counts the outermost occurrence of recursive scopes."
                  : `Regime ${(scope() as { index: number }).index + 1} only.`
              }
              data={view().rows}
              columns={columns()}
              initialSort={[{ id: "selfMs", desc: true }]}
              filterFn={(row, text) => row.name.toLowerCase().includes(text)}
              filterPlaceholder="Find a scope…"
              empty="No scopes on this thread in this span."
              maxHeightClass="run-table-scroll"
            />
            <Show when={view().remainder}>
              {(remainder) => (
                <p class="run-remainder" data-run-remainder>
                  <b>Remainder</b>: {remainder().rows.toLocaleString()} more scopes not
                  listed · {formatMs(remainder().calls, mode() === "per_frame" ? 2 : 0)} calls
                  {unit()} · {formatMs(remainder().selfMs)} ms self{unit()} (
                  {percent(remainder().selfShare)} of traced). Rows plus remainder add up
                  to the traced time; the remainder has no inclusive time because
                  inclusive time does not add up across scopes.
                </p>
              )}
            </Show>
          </>
        )}
      </Show>
    </div>
  );
}
