# UTrace Digest

`uasset utrace digest <trace> [--format text|json]` summarizes one capture into
a small JSON document meant to be uploaded every benchmark run in place of the
full trace. It answers two questions: did the run regress, and which code moved.
It also names a few windows that a slicer should keep at full detail, and lists
findings: candidate problems computed from the exhaustive tables, each with the
numbers, thresholds and falsifier behind it. `uasset utrace diff` compares two
digests (see [Comparing two runs](#comparing-two-runs-utrace-diff)).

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

## Output outline (schema `utrace-digest`, version 2)

```
schema, schema_version
capture      source_bytes, source_fingerprint (fnv1a64), protocol, cycle_frequency,
             start_cycle, cpu_first_cycle/cpu_last_cycle, completed_game_frames, session
range        start_cycle, end_cycle, duration_ms, start{source,...}, end{source,...}
frames       count, begin_cycle[], duration_ms[], gpu_submitted_work_ms[], stats
regimes      method, max_regimes, capped, regimes[{index, first_frame, frame_count,
             start_cycle, end_cycle, duration_ms, frame_time, jitter, variability,
             gpu_submitted_work_ms_per_frame}]
findings     findings[{kind, ...kind fields, severity, score_ms, statement, look,
             thresholds[], falsified_by}]
windows[]    start_cycle, end_cycle, window ("start:end"), duration_ms, frames[],
             includes_following_frame, reasons[{kind, ...}]
threads[]    thread, role, name_source, range: TimerTable, regimes: TimerTable[]
call_trees[] thread, role, regime, frames, traced_ms, min_share, depth_limit,
             aggregated_nodes, evidence, nodes[{parent, depth, kind, name, calls,
             incl_ms, self_ms, pruned_children_ms, *_per_frame}]
workers      waiting_rule, looking_for_work_rule, worker_threads[],
             all_workers{thread: "all workers", range: TimerTable, regimes: TimerTable[]},
             range, regimes[]
annotations  bookmarks{in_range, truncated, bookmarks[]},
             logs{in_range, evidence, log_points[], remainder}
decode       scope begin/end counts, unmatched/unterminated scopes, folds, drops
```

`TimerTable` is `{frames, calls, traced_ms, busy_ms, waiting_ms,
looking_for_work_ms, evidence, rows[], remainder}` with rows
`{name, calls, incl_ms, self_ms, calls_per_frame, incl_ms_per_frame,
self_ms_per_frame}`. Times are milliseconds rounded to microseconds.

Version 2 added `findings`, `workers.all_workers` and the
`complete_above_threshold` row evidence, and the waiting rule now also matches
`MaxTickRate` (the engine's frame-rate limiter sleeps inside
`FEngineLoop_UpdateTimeAndHandleMaxTickRate`), which moves that scope's time
from `busy_ms` to `waiting_ms`. Version 1 digests can still be read by the web
viewer but `utrace diff` refuses them.

## Row modes (`--rows top|complete`)

Totals are always exhaustive; the row mode only decides which scope rows each
`TimerTable` emits. Findings are computed before any table is cut down, so they
never depend on the row mode.

- `top` (default): the top N by self time plus the top N by inclusive time
  (`--top`, default 10, for game, render and RHI threads; half of N for other
  threads). `evidence` is `bounded_top_n` when rows were omitted.
- `complete`: every scope whose self or inclusive time is at least
  `COMPLETE_MIN_SHARE` = 0.00001 of the span's duration (10 us per second of
  span, about 0.007 ms per 680 ms frame). `evidence` is
  `complete_above_threshold {min_share, min_ms, emitted, total}`, where
  `min_ms` is that bar in milliseconds for the table's span, or `exact` when
  nothing fell below it. An absent scope had less than `min_ms`. Per-worker
  tables stay top-N in this mode because work moves between individual workers
  from run to run; `workers.all_workers` is complete instead.

Either way the `remainder` row keeps the omitted rows' calls and self time.
`workers.all_workers` sums every worker thread's rows by scope name, so two
runs compare worker work without lining up individual workers. It follows the
row mode like a game-thread table. On the Hex benchmark capture a complete
digest is about 2.9 times the size of the default one (1.3 MB against 0.46 MB);
see [Measurements](#measurements).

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

## Findings

`findings.findings` lists candidate problems, most severe first and then by
`score_ms`. Every finding is a record with:

| Field | Meaning |
| --- | --- |
| `kind` | the finding kind (a tagged enum; kind-specific fields sit beside it) |
| `severity` | `high`, `medium` or `low`, by the per-kind rules below |
| `score_ms` | frame time the finding implicates, in ms per frame (per second without frames); 0 for findings that are not about time |
| `statement` | one plain line |
| `look` | where to look next: `thread`, `scopes`, `regime`, `start_cycle`, `end_cycle`, and `window` ready for the slicer |
| `thresholds[]` | each threshold the finding passed: `{name, test: at_least or at_most, limit, observed}` |
| `falsified_by` | what observation would show the finding wrong |

Findings are computed from the exhaustive in-memory aggregate during the digest
pass, before any row is cut, so they are identical in both row modes. The
thresholds are constants in `src/utrace_digest/findings.rs` and
`src/utrace_digest/compare.rs`. They are deliberately conservative: a short
list that holds up is worth more than a long one an agent learns to skip.

### `regime_shift`

Two regimes whose median frame times differ materially (the comparison
contract's rule: `material_min_ms` 0.5 ms and `material_min_fraction` 5% of the
earlier regime), with the scopes that account for the change. Steady regimes
are compared with the next steady regime, skipping variable (chaotic) regimes
in between, because a variable regime's per-frame mean is dominated by a few
long frames; `adjacent` says whether the pair is adjacent. With fewer than two
steady regimes every adjacent pair is compared. Fields: `from_regime`,
`to_regime`, `adjacent`, `from_median_ms`, `to_median_ms` and `comparison`, a
[span comparison](#span-comparison). Severity is `high` when the mean frame
time moved by at least `REGIME_SHIFT_HIGH_FRACTION` = 20% of the faster
regime's mean, else `medium`; the score is the absolute mean change.
Falsified by the listed scopes' per-frame self time on the regimes'
representative frames not differing by roughly the stated amounts.

### `dominant_scope`

A Work-class scope (not waiting) whose self time is at least
`DOMINANT_MIN_SHARE` = 20% of its game, render or RHI thread's traced time in a
regime, and at least `DOMINANT_MIN_MS` = 1 ms per frame. One finding per thread
and scope, headlined at the regime with the largest share; `regimes[]` lists
every regime where it crossed. `high` from `DOMINANT_HIGH_SHARE` = 30%, else
`medium`. Falsified by the scope's self time (not inclusive) being a small share
of the thread in a slice of that regime.

### `deep_recursion`

A scope open at least `DEEP_RECURSION_MIN_DEPTH` = 16 times at once on one
thread's stack (directly nested or through other scopes), whose outermost call
lasts at least `DEEP_RECURSION_MIN_MS` = 1 ms and at least
`DEEP_RECURSION_MIN_FRAME_SHARE` = 5% of its regime's median frame time. The
time floor exists because task schedulers routinely nest short retraction
scopes (`FTaskBase::TryRetractAndExecute`) dozens deep for microseconds. The
aggregator remembers, per thread, scope and regime, the deepest outermost call
from depth 8 (`RECURSION_RECORD_MIN_DEPTH`), so memory stays bounded. Fields:
`depth`, `depth_is_lower_bound` (the thread overflowed the 1,024-deep tracked
stack), `outermost_ms`, and the outermost call's `start_cycle`/`end_cycle`,
which are also the `look` window. `high` when the outermost call lasts at least
a median frame, else `medium`; the score is the outermost duration per frame of
its regime.

### `waiting`

A game, render or RHI thread traced for at least `WAITING_MIN_TRACED_SHARE` =
50% of a regime whose waiting-class scopes (see `workers.waiting_rule`) hold at
least `WAITING_MIN_SHARE` = 40% of its traced time. A game, render or RHI
thread whose busy time is at least `SATURATED_MIN_BUSY_SHARE` = 90% of the same
span is reported as `saturated`: evidence, not proof, of what the waiting
thread waits on. The game thread (the frame thread) is always reported:
`high` beside a saturated thread, `medium` without one (then nothing traced
bounds the frame: a frame-rate cap, vsync, the GPU or I/O). A render or RHI
thread is reported only beside a saturated thread, as `low`, since waiting
while nothing is saturated is ordinary pipelining slack. One finding per
thread, headlined at the slowest steady regime where it held (variable regimes
only when no steady one did); `regimes[]` lists every regime where it held.
Falsified if the listed waiting scopes do real work inline, or if a slice shows
the saturated thread idle while this one waits.

### `idle_workers`

At least `IDLE_WORKERS_MIN_THREADS` = 4 worker threads whose summed busy time
is at most `IDLE_WORKERS_MAX_SHARE` = 10% of their thread count in cores, while
a game, render or RHI thread is saturated (busy at least 90% of the span).
Reported for the whole range when the range qualifies, else for the
qualifying regime with the fewest busy worker cores; `regimes[]` lists every
qualifying regime. Always `medium`, score 0. Falsified by untraced worker work
(busy cores count only traced worker scopes), or by the saturated thread's
work being unable to run off-thread.

### `outlier_frames`

Frames in a steady regime that take at least `OUTLIER_MIN_RATIO` = 2 times the
regime's median and at least `OUTLIER_MIN_EXCESS_MS` = 4 ms more. Variable
regimes are skipped: a frame twice a chaotic median is ordinary there. Outliers
are known from frame durations before the CPU pass, so the
`MAX_PROBED_FRAMES` = 3 most extreme are probed: their per-scope self time and
calls on the game, render and RHI threads are kept, and each probe is compared
with the rest of its regime (the regime minus that frame) using the same span
comparison as `regime_shift`. One finding per regime: `outlier_frames` (count),
up to `MAX_LISTED_OUTLIERS` = 5 `worst` frames with their cycles, and `probes`.
`medium` when at least `OUTLIER_MEDIUM_SHARE` = 1% of the regime's frames are
outliers (enough to move its p99), else `low`; the score is the summed excess
over the median per frame of the regime. The probe compares one frame with a
mean, so a scope that is bursty by design can differ without being the cause.

### `log_repetition`

A log point (category, verbosity and format, as in `annotations.logs`) firing
at least `LOG_MIN_COUNT` = 100 times in range at a rate of at least
`LOG_MIN_PER_SECOND` = 10 per second. With at least
`LOG_MULTIPLE_MIN_SPANS` = 3 regimes and no dropped log messages, the pass
looks for an exact multiple: a factor `m` from 1 to `LOG_MULTIPLE_MAX_FACTOR` =
16 such that the message count equals `m` times the whole game frames in every
regime (`of: game_frames`), or else `m` times the calls of one scope in every
regime (`of: scope_calls`, any non-worker thread or the all-workers table, with
at least `LOG_MULTIPLE_MIN_CALLS` = 20 calls). The match must be exact in every
regime; there is no tolerance, so a near multiple is not claimed. A multiple
makes the finding `medium`, else it is `low`; the score is 0. A multiple is a
count coincidence across regimes, not a call-stack link.

On the Hex benchmark the hand investigation noticed a physics warning firing
about five times per spawned object. In the digest's regimes that warning is
5.00, 5.69 and 5.03 times the calls of `USkeletalMeshComponent::OnCreatePhysicsState`,
so it is not an exact multiple in every regime and no multiple is claimed.

### Span comparison

`regime_shift`, the outlier probes and `utrace diff` share one comparison
(`src/utrace_digest/compare.rs`). Scopes are matched by thread name plus scope
name. Values are per frame when both sides have whole frames, otherwise per
second (`unit`).

- `bounding_thread`: the game, render or RHI thread with the highest busy share
  on the slower side.
- `attribution`: the mean-frame-time change on the bounding thread, split into
  up to `MAX_ATTRIBUTED_SCOPES` = 8 listed scopes and an explicit remainder:
  `listed_ms + other_scopes_ms + untraced_ms + span_edge_ms ==
  frame_change_ms` up to rounding. This is an identity per side: mean frame =
  sum of self time per frame + untraced time per frame - span edge per frame,
  where the span edge is the span's time outside whole frames per frame (the
  first regime starts at the range start, not its first frame).
  `other_scopes_ms` includes scopes whose change is unknown because a bounded
  table omitted them.
- A scope is listed when its self time per unit moved by at least
  `SCOPE_MIN_DELTA_MS` = 0.5 ms and by at least `SCOPE_MIN_RELATIVE` = 10% of
  its larger side. `change` is `new` (absent or negligible on the baseline:
  under `NEGLIGIBLE_FRACTION` = 1% of the candidate's self time and under one
  call per unit), `vanished` (the reverse), `gained` or `lost`. Each move
  carries both sides' self time and calls per unit and `calls_ratio`.
- `other_threads`: up to `MAX_OTHER_THREAD_MOVES` = 3 listed moves on each
  other matched game, render or RHI thread and the all-workers table. Threads
  with role `other` (audio, I/O, ...) run at their own rate, so their
  per-frame values scale with frame length; they are matched but not listed.
- `call_changes`: up to `MAX_CALL_CHANGES` = 5 scopes whose self time did not
  move materially but whose calls per unit multiplied or collapsed by at least
  `CALLS_MIN_RATIO` = 2, with at least `CALLS_MIN_PER_UNIT` = 1 call and
  `CALLS_MIN_SELF_MS` = 0.1 ms per unit on the larger side, on the same threads.
- `not_comparable`: what could not be established, never treated as zero:
  `unnamed_thread` (named by capture-local id), `thread_missing`,
  `bounded_table` (scopes present on one side but absent from the other side's
  top-N table) and `no_frames`. A scope absent from a `complete_above_threshold`
  table is compared as zero with `absent_below_ms` set to the bar.

## Comparing two runs (`utrace diff`)

`uasset utrace diff <baseline-digest> <candidate-digest> [--format text|json]`
compares two digest JSON files, typically yesterday's run and today's. Output
schema `utrace-digest-diff`, version 1:

```
schema, schema_version
baseline, candidate   source_fingerprint, build, frames, duration_ms
range_start, range_end   the range rule both digests used, e.g. bookmark "Measuring"
compared       whole_range
frame_time     baseline, candidate (FrameStats), mean_delta_ms, p50_delta_ms,
               p99_delta_ms, p99_delta_fraction, material, mean_material,
               p50_material, rule
comparison     a span comparison over the whole ranges (see above)
notes[]
```

- `frame_time.material` applies the comparison contract's rule to p99: at
  least 0.5 ms and at least 5% of the baseline. It is a materiality rule, not a
  significance test. `mean_material` and `p50_material` apply the same rule to
  the mean and the median, because p99 of a short run is close to its worst
  frame and a run can shift without moving it. The text verdict names each
  statistic that moved.
- Whole ranges are compared. Regimes are detected per run and do not line up
  across runs, so regime N of one run is never matched with regime N of the
  other.
- Threads are matched by name. Threads named by capture-local id are reported
  as `unnamed_thread`; per-worker tables are not matched and workers are
  compared through `workers.all_workers`.
- The attribution explains the mean-frame-time change on the bounding thread,
  with the explicit remainder described above.
- Digest both runs with `--rows complete`: with top-N tables, scopes that fall
  out of the top rows on one side are reported as `bounded_table` and their
  change stays in the remainder.
- The command refuses (exit 3, error kind `incompatible`) a file that is not a
  `utrace-digest`, a digest whose `schema_version` is not the current one, and
  two digests whose ranges were chosen by different rules (different bound
  sources, or different bookmark queries). Malformed JSON exits 2
  (`malformed_data`); unreadable files exit 4 (`io`).

## Measurements

Release build, Windows 11, wall time of the whole command writing JSON to a
file, range of three alternating runs. Version 1 is the digest before
findings. Sizes are compact JSON bytes.

| Capture | v1 default | v2 default | v2 `--rows complete` |
| --- | --- | --- | --- |
| Hex nocsv, 120 MB, bookmarks, 87 frames | 3.91-3.97 s, 426,029 B | 4.10-4.17 s, 460,623 B | 4.11-4.19 s, 1,323,667 B |
| Hex, 153 MB, bookmarks, 94 frames | 4.88-4.91 s, 720,334 B | 5.02-5.04 s, 753,187 B | 5.01-5.05 s, 2,068,705 B |
| mbresearch, 371 MB, 3,523 frames | 12.83-12.99 s, 233,802 B | 13.28-13.44 s, 260,974 B | 13.26-13.45 s, 581,782 B |

Instrumented builds put the findings pass itself at about 5 ms; the rest of
the difference (about 0.1-0.15 s on the Hex captures) is the per-event
recursion-depth and probe bookkeeping in the CPU pass. Complete rows cost no
measurable time; their size comes mostly from the game and render thread
tables (about 500 and 300 rows per span on Hex) and the complete all-workers
table.
