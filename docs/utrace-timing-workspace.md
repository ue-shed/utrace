# Browser timing workspace

The single-capture `/utrace` route uses a timing workspace with a persistent
frame navigator, CPU tracks, and a resizable analysis panel. Files are still
parsed locally in the existing WASM worker. The comparison and asset routes
remain available.

## Working with a capture

1. Open or drop a `.utrace` file. Frame markers, CPU tracks, and selected-range
   timers become available while the file is read. The first frame is selected
   automatically; partial results are labeled until analysis completes.
2. Click a frame or drag directly on the chart. Arrow keys move the selection,
   Shift extends it, and Escape clears it. Use **Fit peaks** to include startup
   hitches above the default 50 ms scale. Selections follow actual timestamps,
   including when drawing downsampled points. Marker selections use their recorded CPU clock bounds,
   independent of CPU metadata frame IDs.
3. The timing view returns a bounded overview of the longest visible CPU scopes
   in the requested range, ordered by time. GameThread and render threads appear
   before background workers. Zoom and analyze a smaller range for finer detail. The Timers panel independently
   aggregates **all indexed intervals** in the selected range before bounding
   its response; it does not merge per-frame top-N summaries or sum the visible
   timeline bars.
4. Select a timer row to inspect its first returned occurrence. Select a span
   to highlight its timer. The inspector retains parent/child navigation,
   occurrence navigation, and local inclusive/self time.
5. Zoom the timeline with its ruler drag or Ctrl/Cmd+wheel. **Analyze visible
   range** makes the zoomed window the shared analysis selection. Ordinary zoom
   changes the viewport without silently changing the timer statistics.
6. Switch details panels without losing the CPU timeline. Resize the timing
   view by dragging its separator or using the arrow keys on the separator.

The Frames panel contains the previous correlated CPU frame list. Timers now
means timer aggregates. GPU, Counters, Memory, I/O, Tasks, Logs & bookmarks,
Overview, and Capture preserve the useful existing analysis tools. The GPU
panel also renders queried GPU work as queue tracks; its GPU timestamps are
explicitly independent of the CPU clock.

## Accuracy boundaries

- Capture-wide timer rows retain the existing inclusive scope totals. Selected
  rows show clipped inclusive time, overlapping-span count, begin-in-range count,
  and mean clipped duration per overlapping span. Selected-range rows group
  metadata instances by timer definition, matching capture-wide scope identities. That mean is not the mean
  duration of complete calls whose beginning happened inside the range.
- Parent/child context and self time in the span inspector describe returned
  intervals. Truncated timeline results explicitly label their estimates. These
  are not exhaustive, aggregated Callers/Callees trees.
- Index truncation and bounded timer responses are visible. Query failures show
  an error and retry action. Same-range refreshes retain visible rows; rows from
  a different range are hidden while its query is pending; clearing a range invalidates outstanding timeline requests.
- The other provider panels retain their existing sampling and selection
  semantics. This change does not claim full Unreal Insights feature parity,
  GPU/CPU clock synchronization, or exhaustive allocation/task graphs.
- The frame navigator uses a custom SVG brush sharing the exact chart time scale.
  TanStack Charts remains the renderer for other statistical charts. CPU/GPU interval
  timelines remain custom SVG; this change fixes reactive bar positioning on
  zoom and does not claim a Canvas rendering speedup.

## Progressive analysis boundaries

The WASM session now builds append-only CPU timeline pages during ingestion and
accepts queries against those pages between read chunks. Queries borrow the
existing pages and catalog; they do not copy the capture or rebuild a second
index. Live metadata records register timer definitions as they arrive. The
worker yields periodically to handle queries and cancellation. Final catalog
resolution fills in rendered metadata names.

The final provider aggregation and serialization pass remains synchronous in the
worker. Existing charts, selection controls, and local timeline zoom stay usable,
but new worker queries during that pass wait for it to finish. GPU and the other
provider panels still become available only after completion. This is an initial
usable-data improvement, not full Insights streaming or functional parity.

Normal-stream `NewTrace` and `ThreadInfo` records are decoded before provider
analysis, restoring frequency conversion and thread names for the MBResearch
capture. Progressive sessions reuse that metadata at finish rather than scanning
all normal events again.

## Verification

`web/e2e/utrace-workspace.spec.ts` uses the committed tiny comparison trace with
the production WASM parser. It checks capture-wide and clipped range totals,
frame selection, occurrence navigation, zoom geometry, panel persistence,
resizing, clearing selections, invalid-file recovery, and narrow layouts.
These are functional checks, not representative performance measurements.

The historical benchmark's `browser.timers_tab.paint` span now measures opening
the **Frames** panel (formerly labeled Timers). The existing report field names
are retained for compatibility. The redesigned initial dashboard includes the
frame navigator and a virtualized timer table, so historical UI timing baselines
must not be treated as measurements of this new layout. Timer-stat queries have
their own `wasm.timer_stats.query_and_serialize` span, distinct from interval
queries.

For a real-capture streaming check (first tracks before completion, chart selection
while loading, valid millisecond values, and a full-range timer query):

```powershell
$env:UTRACE_WORKSPACE_TRACE = "D:\git\utrace\tests\fixtures\local\mbresearch-demoarena-120s-preview.utrace"
npx playwright test e2e/utrace-workspace.spec.ts
```

The test attaches first-track and completion timings and screenshots. Without
that environment variable it is explicitly skipped. `tests/utrace_live.rs`
checks normal-stream metadata, late clock backfill, arbitrary chunk boundaries,
and agreement between live and finished CPU queries using a committed fixture.

On September 7, 2026, a single browser validation of the 370,996,713-byte
MBResearch DemoArena capture showed CPU tracks at 1,705 ms and completed at
16,805 ms. The test selected another chart range before completion and checked
full-range timer aggregation afterward. These are observed load milestones for
this capture, not a native-vs-WASM benchmark or a multi-run median.
