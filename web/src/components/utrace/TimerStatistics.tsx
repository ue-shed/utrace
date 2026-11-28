import { Show, createMemo, createResource, createSignal, onCleanup } from "solid-js";
import type { ColumnDef } from "@tanstack/solid-table";
import { SortableTable } from "./SortableTable";
import type { TimingDataProvider } from "../../lib/timing-data";
import { IndexQueryError, isAbort } from "../../lib/utrace-index/client";
import { formatMiB } from "../../lib/utrace-index/range-source";
import type { CpuScopeSummary } from "../../lib/types";

export type TimerIdentity = { specId: number; metadataId?: number };
export type TimerRange = {
  start_cycle: number;
  end_cycle: number;
  thread?: number;
};
type TimerRow = TimerIdentity & {
  name: string;
  count: number;
  begins: number;
  cycles: number;
  /** Exclusive time; only selected-range queries report it. */
  selfCycles?: number;
};

export function TimerStatistics(props: {
  provider?: TimingDataProvider;
  revision?: number;
  partial?: boolean;
  range: TimerRange | null;
  scopes: CpuScopeSummary[];
  cycleFrequency?: number;
  selected: TimerIdentity | null;
  onSelect: (timer: TimerIdentity) => void;
  /** Heading and caption when no range is selected (defaults: capture-wide). */
  wideTitle?: string;
  wideSubtitle?: string;
}) {
  // Ranges the person chose to load past the index byte budget.
  const [unbounded, setUnbounded] = createSignal<string>();
  const rangeKey = (range: TimerRange) => `${range.start_cycle}:${range.end_cycle}:${range.thread ?? ""}`;
  const source = createMemo(() =>
    props.provider && props.range
      ? {
          provider: props.provider,
          key: props.provider.key,
          options: {
            ...props.range,
            limit: 10_000,
            group_by: "timer" as const,
          },
          revision: props.revision,
          unbounded: unbounded() === rangeKey(props.range),
        }
      : false,
  );
  // A new range abandons the previous query, so its reads stop.
  let controller: AbortController | undefined;
  onCleanup(() => controller?.abort());
  const [query, { refetch }] = createResource(source, async (request) => {
    controller?.abort();
    controller = new AbortController();
    const data = await request.provider.timerStats(request.options, {
      signal: controller.signal,
      maxBytes: request.unbounded ? Infinity : undefined,
    });
    return { data, request };
  });
  const budgetError = () =>
    query.error instanceof IndexQueryError && query.error.kind === "budget" ? query.error : undefined;
  // Keep a same-range live refresh visible, but never relabel stale rows as a new range.
  const result = () => {
    const current = source();
    if (query.error || !current) return;
    const value = query();
    if (!value || value.request.key !== current.key) return;
    const previous = value.request.options;
    if (
      previous.start_cycle !== current.options.start_cycle ||
      previous.end_cycle !== current.options.end_cycle ||
      previous.thread !== current.options.thread
    )
      return;
    return value;
  };
  const rows = createMemo((): TimerRow[] =>
    props.range
      ? (result()?.data.timer_stats.timers ?? []).map((timer) => ({
          specId: timer.spec_id,
          metadataId: timer.metadata_id,
          name: timer.rendered_name ?? timer.name,
          count: timer.overlap_count,
          begins: timer.begin_count,
          cycles: timer.clipped_inclusive_cycles,
          selfCycles: timer.clipped_self_cycles,
        }))
      : props.scopes.map((timer) => ({
          specId: timer.spec_id,
          name: timer.name,
          count: timer.count,
          begins: timer.count,
          cycles: timer.total_cycles,
        })),
  );
  const milliseconds = () => (props.cycleFrequency ?? 0) > 0;
  const value = (cycles: number) =>
    milliseconds() ? (cycles * 1000) / props.cycleFrequency! : cycles;
  const formatted = (cycles: number) =>
    value(cycles).toLocaleString("en-US", {
      maximumFractionDigits: milliseconds() ? 3 : 0,
    });
  const columns = createMemo<ColumnDef<TimerRow, unknown>[]>(() => [
    {
      accessorKey: "name",
      header: "Timer",
      cell: (info) => (
        <button
          class="timer-name-button"
          onClick={() => props.onSelect(info.row.original)}
        >
          <span class="timer-dot" />
          {info.getValue<string>()}
        </button>
      ),
    },
    {
      accessorKey: "count",
      header: props.range ? "Overlapping spans" : "Instances",
      cell: (info) => info.getValue<number>().toLocaleString(),
    },
    {
      accessorKey: "cycles",
      header: milliseconds() ? "Inclusive (ms)" : "Inclusive (cycles)",
      cell: (info) => formatted(info.getValue<number>()),
    },
    {
      id: "average",
      accessorFn: (row) => (row.count > 0 ? row.cycles / row.count : 0),
      header: props.range ? "Avg. clipped / span" : "Avg. / instance",
      cell: (info) => formatted(info.getValue<number>()),
    },
    {
      accessorKey: "begins",
      header: "Begins in range",
      cell: (info) => info.getValue<number>().toLocaleString(),
    },
    ...(props.range
      ? [
          {
            id: "self",
            accessorFn: (row: TimerRow) => row.selfCycles ?? -1,
            header: milliseconds() ? "Self (ms)" : "Self (cycles)",
            cell: (info) => {
              const cycles = info.getValue<number>();
              return cycles < 0 ? "—" : formatted(cycles);
            },
          } satisfies ColumnDef<TimerRow, unknown>,
        ]
      : []),
  ]);
  const incomplete = () => result()?.data.timer_stats.index.truncated;
  const bounded = () => result()?.data.timer_stats.truncated;

  return (
    <div
      class="timer-statistics"
      data-timer-statistics
      aria-busy={query.loading}
    >
      <Show when={budgetError() && props.range}>
        <div class="banner run-budget" role="status" data-timer-budget>
          <strong>This range is large for an index read.</strong>{" "}
          Timer statistics read every page of the range: about{" "}
          {formatMiB(budgetError()!.neededBytes ?? 0)} here. Select a frame or a shorter
          range, pick one thread, or load it anyway.
          <button
            class="btn compact"
            onClick={() => props.range && setUnbounded(rangeKey(props.range))}
          >
            Load anyway
          </button>
        </div>
      </Show>
      <Show when={query.error && !budgetError() && !isAbort(query.error) && props.range}>
        <div class="banner error" role="alert">
          Timer query failed: {query.error instanceof Error ? query.error.message : String(query.error)}
          <button class="btn compact" onClick={() => void refetch()}>
            Retry timer query
          </button>
        </div>
      </Show>
      <Show when={props.partial || incomplete() || bounded()}>
        <p class="workspace-notice" role="status">
          {props.partial
            ? "Analysis is continuing. These totals cover events received so far."
            : incomplete()
              ? "The retained index is incomplete. These totals cover only indexed events."
              : "Showing the first 10,000 timer identities by cost. Each returned row aggregates all matching indexed intervals."}
        </p>
      </Show>
      <SortableTable
        title={
          props.range
            ? "Timers in selected range"
            : (props.wideTitle ?? "Capture-wide timers")
        }
        subtitle={
          props.range
            ? "Inclusive time is clipped to the selection, so parent and child times overlap. Self time excludes direct children on the same thread."
            : (props.wideSubtitle ??
              "Inclusive totals across the capture. Select a time range to recompute its timers.")
        }
        data={rows()}
        columns={columns()}
        initialSort={[{ id: "cycles", desc: true }]}
        filterFn={(row, text) => row.name.toLowerCase().includes(text)}
        filterPlaceholder="Find a timer…"
        empty={
          query.loading
            ? "Computing timer statistics…"
            : props.range && !props.provider
              ? "Waiting for the capture index…"
              : "No timers in this range."
        }
        onRowClick={props.onSelect}
        rowClass={(row) => ({
          selected:
            row.specId === props.selected?.specId &&
            row.metadataId === props.selected?.metadataId,
        })}
        maxHeightClass="workspace-table-scroll"
      />
    </div>
  );
}
