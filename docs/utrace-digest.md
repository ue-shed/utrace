# UTrace Digest

`uasset utrace digest <trace> [--format text|json]` summarizes one capture into
a small JSON document meant to be uploaded every benchmark run in place of the
full trace. It answers two questions: did the run regress, and which code moved.
It also names a few windows that a slicer should keep at full detail.

## Analysis range

The digest describes one half-open cycle range `[start, end)`.

| Flag | Bound |
| --- | --- |
| `--start-cycle <n>` / `--end-cycle <n>` | explicit cycles |
| `--from-bookmark <text>` | first bookmark whose rendered message contains `<text>` |
| `--to-bookmark <text>` | first bookmark after the start containing `<text>` |
| (default) | begin of the first and end of the last completed Game frame |

With no frames and no explicit bound, the CPU event extent is used. `range.start`
and `range.end` record which rule chose each bound (`source` tag). Empty ranges
and unmatched bookmarks are rejected (exit 64, error kind `range`).

Frames are counted in the range only when they lie entirely inside it. Scope
time is clipped to the range; a call is counted where its scope began.

## Regimes

Frame-time regimes come from deterministic binary segmentation of
`ln(frame time)` with an L1 (median) cost on two series: the level and the
frame-to-frame roughness. One outlier cannot lower the cost of a split, a
regime needs at least eight frames (and at least 2% of the range), each split
must clear a penalty scaled by the segment's own robust noise, and the two sides
must differ by at least 5% in median level or 0.1 in median roughness. The
number of regimes is capped (`--max-regimes`, default 6) and `regimes.capped`
reports a refused split. The full rationale is in `src/utrace_digest/regimes.rs`.

Regime cycle spans tile the range: regime 0 starts at the range start, each
later regime at its first frame, the last ends at the range end. Per-regime
tables therefore sum to the range tables.

## Output outline (schema `utrace-digest`, version 1)

```
schema, schema_version
capture      source_bytes, source_fingerprint (fnv1a64), protocol, cycle_frequency,
             start_cycle, cpu_first_cycle/cpu_last_cycle, completed_game_frames, session
range        start_cycle, end_cycle, duration_ms, start{source,...}, end{source,...}
frames       count, begin_cycle[], duration_ms[], gpu_submitted_work_ms[], stats
regimes      method, max_regimes, capped, regimes[{index, first_frame, frame_count,
             start_cycle, end_cycle, duration_ms, frame_time, jitter, variability,
             gpu_submitted_work_ms_per_frame}]
windows[]    start_cycle, end_cycle, window ("start:end"), duration_ms, frames[],
             includes_following_frame, reasons[{kind, ...}]
threads[]    thread, role, name_source, range: TimerTable, regimes: TimerTable[]
call_trees[] thread, role, regime, frames, traced_ms, min_share, depth_limit,
             aggregated_nodes, evidence, nodes[{parent, depth, kind, name, calls,
             incl_ms, self_ms, pruned_children_ms, *_per_frame}]
workers      waiting_rule, looking_for_work_rule, worker_threads[], range, regimes[]
annotations  bookmarks{in_range, truncated, bookmarks[]},
             logs{in_range, evidence, log_points[], remainder}
decode       scope begin/end counts, unmatched/unterminated scopes, folds, drops
```

`TimerTable` is `{frames, calls, traced_ms, busy_ms, waiting_ms,
looking_for_work_ms, evidence, rows[], remainder}` with rows
`{name, calls, incl_ms, self_ms, calls_per_frame, incl_ms_per_frame,
self_ms_per_frame}`. Times are milliseconds rounded to microseconds.

## Comparison rules

- Scope rows are keyed by scope name plus thread name, never by capture-local
  spec, metadata or thread ids. Metadata scopes use their spec name. Threads
  without `$Trace.ThreadInfo` are named `thread <id>` with
  `name_source: capture_local_id` and do not match across runs. Repeated thread
  names get a ` #n` suffix in thread-id order.
- Totals are exhaustive: every scope event in range contributes to `calls`,
  `traced_ms` and the per-class times. Only emitted rows are bounded: the top N
  by self time plus the top N by inclusive time per table (N = `--top`, default
  10, for game, render and RHI threads; half of N for other threads). The
  `remainder` row holds the omitted rows' calls and self time, so
  `sum(rows.self_ms) + remainder.self_ms == traced_ms` up to rounding. The
  remainder has no inclusive time because inclusive time is not additive.
  `evidence` is `exact` or `bounded_top_n` (see
  `docs/utrace-comparison-contract.md`); absence from a bounded table does not
  mean a scope was removed.
- Self time accrues to the scope on top of each thread's stack. Inclusive time
  counts only the outermost open occurrence of a name, so recursive scopes are
  not double counted. The dashboard's `cpu.scopes` sums every occurrence, so
  its inclusive time is higher for recursive scopes; calls match exactly.
- Call trees aggregate by call path for the game, render and RHI threads, per
  regime. Paths deeper than 256 fold into one `depth_limit` node; nodes below
  `--tree-min-share` (default 1%) of the thread's traced time are pruned into
  their parent's `pruned_children_ms`.
- Worker utilisation sums self time over threads whose name contains `Worker`
  (or starts with `TaskGraphThread`), split into busy, waiting and
  looking-for-work by the scope-name rules stated in the output, and divides by
  the span duration to give average cores.
- `gpu_submitted_work_ms` is the progressive frame provider's sum of GPU work
  durations grouped by CPU submit time, attributed to the Game frame active
  when each frame marker began. Overlapping queues can exceed the frame time.

## Windows

For each regime the frame nearest the regime median is selected, plus the worst
frame in range and the frame nearest the range p95 (nearest rank). Picks are
de-duplicated by frame. Each window runs from the chosen frame's begin to the
end of the following Game frame, because render-thread and GPU work for a frame
lands later; overlapping windows are merged with all their reasons. `window` is
ready for the slicer's `--window <start_cycle>:<end_cycle>` flag.
