import { Show, createMemo, createResource } from "solid-js";
import type { ColumnDef } from "@tanstack/solid-table";
import { SortableTable } from "./SortableTable";
import { queryUtraceTimerStatsWithWasm } from "../../lib/wasm-worker-client";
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
  sessionId?: string;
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
  const source = createMemo(() =>
    props.sessionId && props.range
      ? {
          sessionId: props.sessionId,
          options: {
            ...props.range,
            limit: 10_000,
            group_by: "timer" as const,
          },
          revision: props.revision,
        }
      : false,
  );
  const [query, { refetch }] = createResource(source, async (request) => ({
    ...(await queryUtraceTimerStatsWithWasm(request)),
    request,
  }));
  // Keep a same-range live refresh visible, but never relabel stale rows as a new range.
  const result = () => {
    const current = source();
    if (query.error || !current) return;
    const value = query();
    if (!value || value.request.sessionId !== current.sessionId) return;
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
      <Show when={query.error && props.range}>
        <div class="banner error" role="alert">
          Timer query failed: {String(query.error)}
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
            : props.range && !props.sessionId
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
