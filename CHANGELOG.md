# Changelog

## Unreleased

## 0.6.0 - 2026-12-03

This release removes the 1 GiB decoded-stream ceiling on native builds and
replaces full-trace heap buffering with true streaming decode for `digest`,
`slice`, and `bundle` plus disk-backed stream storage and window-culled CPU
timelines for `index build`. It also drops unclosed CPU scopes at end-of-trace
instead of clamping them to the final timestamp, preventing gated/filtered
captures from polluting digest totals and overflowing call stacks.

### Added

- Native CLI `--max-decoded-bytes <n>` flag (`0` = unlimited, default unlimited
  on native; browser/wasm builds keep the 1 GiB cap). Exceeding the cap exits
  with code `7` and `resource_limit` in JSON mode.
- Forward-only packet streaming transport (`src/utrace_transport.rs`) and
  zero-temp-file streaming implementations of `utrace digest`, `utrace slice`,
  and `utrace bundle`.
- Disk-backed decoded streams (`StreamStorage::TempFiles`, spilling streams
  over 64 KiB to OS temp files and memory-mapping them on finish) and
  read-only `mmap` input in the native `uasset` CLI.
- Fast bookmarks-only `utrace index build --no-dashboard --no-digest --no-scopes`
  streaming path using `StreamBuffer::DiscardTail`.
- Optional `unterminated_scopes_dropped` / `unterminated_cpu_scopes_dropped`
  counters in digest thread tables, index build reports, and bundle manifests
  when unclosed CPU scopes are dropped at EOF.

### Changed

- **Drop unclosed CPU scopes at EOF:** CPU scopes whose `Begin` has no matching
  `End` before their thread's stream ends are dropped from `digest`, `slice`,
  and `index` timelines instead of being clamped to the thread's last cycle.
  Closed children nested inside an unclosed scope keep their own inclusive and
  self time as if the unclosed ancestor were not present.
- Windowed `utrace index build --window <start>:<end>` culls out-of-window CPU
  timeline pages during construction while preserving balanced stack
  transitions across culled pages.

## 0.5.0 - 2026-11-30

This release makes UTrace indexes small enough to keep and share. The same
Hex 30 s benchmark index is 49.6 MB exact (85.9 MB in 0.4.0), 20.7 MB with
the opt-in lossy flags, and under 9 MB when only the interesting windows keep
their detail. A browser or Node program can now open an index with range
reads, fetching only what a view needs.

### Changed

- **Index format version 3.** Indexes from 0.4.0 (version 2) and older are
  rebuilt next to a trace target and rejected when given explicitly.
- Index blobs are compressed with pure-Rust DEFLATE by default; `index build
  --codec deflate|lz4|none` picks another codec.
- CPU pages store unsigned cycle deltas from the page start and a per-page
  timer palette.
- Scope instance rows are no longer duplicated per scope by default
  (`--row-cap 0`): ranged `instances` and `callers` come from the pages.
  Scope records are stored in compressed blocks of 256.
- GPU pages and frames are stored column by column.
- Every index build keeps only the spec, metadata, log point and GPU name
  catalog entries its pages and events use.
- CPU pages are split at gaps of 1.5 s or more.
- Index reads are bounded: decoded pages, scope blocks and overview chunks
  share byte-budgeted caches, and batched reads have raw and decoded byte
  limits.

### Added

- `index build --slim-dashboard` (leaves out the dashboard's per-thread and
  per-scope tables, which the index answers itself) and `--no-dashboard`.
- Windowed builds: `index build --window <start>:<end>` (repeatable) or
  `--auto-windows` (the digest's windows) keep full CPU and GPU detail only
  inside the windows, in one pass over the trace. Frames, the digest,
  bookmarks and the dashboard still cover the whole capture; log messages
  are kept only inside the windows, so log queries cover the kept windows.
  The manifest lists `kept_windows`. `--no-scopes` leaves out the scope tables.
  GPU work is kept per queue: on a queue whose timestamps share the CPU
  clock, an interval is kept when it overlaps a window or a CPU frame that
  overlaps one, and GPU frames are kept whole; other queues keep everything.
- Lossy builds: `index build --min-scope-us <x> --time-resolution-us <x>`.
  The first drops CPU scopes that ended and lasted less than `x`
  microseconds, keeping each timer's elided count and total time in the
  scope tables (`elided_instance_count`, `elided_duration_cycles`); the
  second stores CPU timestamps rounded down to multiples of `x`
  microseconds. Frames, the digest, dashboard, bookmarks, logs and GPU
  intervals stay exact; the manifest records `cycle_quantum` and
  `scope_elision`. Both flags are opt-in; builds without them keep every
  scope at full resolution. With windows,
  scopes are chosen on their source cycles before rounding.
- Lossy indexes built with `--min-scope-us` store a compact summary of the
  dropped scopes per CPU page (new `ElisionDirectory` section and
  `ElisionSummaries` region, about 0.75 MB on the Hex 30 s benchmark).
  Range `timers` add them back: each timer's count, inclusive and self time,
  with the dropped children's time taken off their kept parents' self time,
  prorated for pages partly inside the range. Such results carry
  `approximate: true`. Ranged `instances` and `callers` report the range's
  elided totals instead of the whole capture's (`elided_approximate` when
  prorated).
- `index verify` takes the lossy flags and checks a windowed or lossy index
  against the exact timeline: kept intervals, GPU frames and counts, elided
  totals and elision summaries.
- `index info` prints `detail: exact` for exact indexes.
- npm: `@ue-shed/utrace-parser-wasm/index-reader` opens a `.utidx` in the
  browser or Node over byte ranges (`openUtraceIndex`, `UtraceIndexClient`,
  `UtraceIndexSession`, `urlBackend`, `fileBackend`, `bufferBackend`), with
  TypeScript types for the manifest, including `kept_windows` and the codec.
  Sessions now also answer call trees.

### Fixed

- Ranged `instances` and `callers` list a scope left open after its thread's
  last event.
- Supplying adjacent byte ranges to an index session no longer copies the
  whole buffered prefix each time.
- A GPU query without a range lists every stored interval, including a
  zero-length one at timestamp zero.
- Index sessions merge overlapping supplied ranges with the newest bytes
  winning, and count retries once.

### Known limitations

- In a lossy windowed index, when a thread stores no page in a kept window,
  that window's dropped scopes on the thread are summarized on its page in
  a neighbouring window, so a range over that other window counts them.
  Whole-capture and whole-thread totals are right.
- Captures over 1 GiB, or with 2^24 or more synced events (the 24-bit event
  serial's range), are not decoded yet.

## 0.4.0 - 2026-11-29

This release makes a `.utrace` file usable as the daily source for a
benchmark: an agent or a person can ask what is wrong with a run, check the
answer against the capture in milliseconds, compare two runs, and open any part
of the run in the browser without downloading the trace.

### Added

- `uasset utrace digest`: a compact summary of a run (frames, regimes of
  similar frame time, per-thread timer tables, call trees, worker use, logs and
  bookmarks) with a choice of analysis range by cycles or bookmark text.
  `--rows complete` lists every row instead of the top rows and a remainder.
- Digest findings: ranked statements of what is wrong (regime shifts, dominant
  scopes, deep recursion, waiting, idle workers, outlier frames, repeated
  logs), each with where to look, the thresholds it crossed and what would
  falsify it.
- `uasset utrace diff <a> <b>`: compares two digests and attributes the
  frame-time change to scopes on the thread that bounds the frame. Mean, median
  and p99 changes are each marked material or not.
- `uasset utrace slice`: writes a smaller, valid `.utrace` holding full detail
  for chosen windows only.
- `uasset utrace bundle`: writes a digest, a slice of the windows the digest
  chose and a manifest, for upload. `--index` also writes an index.
- `uasset utrace index`: an on-disk index (`<trace>.utidx`) built on the first
  query and reused afterwards, with commands for frames, intervals, timers,
  call trees, scope instances, callers, logs, bookmarks, GPU frames and
  findings. An index tied to a changed trace is rebuilt; an index given
  explicitly is never rebuilt and exits with code 8 when stale.
  `uasset utrace index verify` checks an index against a fresh decode.
- `docs/utrace-agent-guide.md`: how to go from a capture to findings with
  evidence.
- Web: a timing workspace on `/utrace` with a frame navigator, CPU tracks that
  fill in while the capture loads, and range timer statistics.
- Web: `/utrace/run` opens a bundle (digest overview first, slices on demand)
  or an index (`?index=<url>` or a local `.utidx`) by HTTP byte ranges, with
  findings that open their window in the timing workspace, any frame at full
  detail, and every instance of a scope with its callers.
- Bounded decoders for seven event types that were reported raw:
  `$Trace.BandwidthStats`, `$Trace.MemoryStats`,
  `RenderTrace.CommandListCreatedMessage`, and the CSV profiler's
  `BeginCapture`, `EndCapture`, `Metadata` and `Event`.

### Fixed

- The serial merge now dispatches synchronised events in serial order. The
  large `missing_serial_count` values reported before were an artefact of the
  old order; the count now means serials inside the captured range that no
  event carries.
- CPU scopes whose metadata is defined on another thread are no longer dropped
  from timelines and scope totals (85,975 to 2,207,726 scopes per capture on
  the benchmark captures checked).
- Normal-stream `NewTrace` and `ThreadInfo` records are decoded, restoring
  frequency conversion and thread names for captures that carry them there.

### Changed

- The dashboard schema stays at version 2. `missing_serial_count` and the
  scope totals change in value as described under Fixed.
- New contracts: digest (`utrace-digest` version 2), diff
  (`utrace-digest-diff` version 1), run bundle (`utrace-run-bundle` version 1)
  and index (format version 2).

### Performance

- Browser opening of a capture is about 47% faster, from overlapping timeline
  construction with provider analysis and removing repeated allocations.
- On a 120 MB benchmark capture: digest 3.6 s, bundle 7.2 s (about 6 MB
  gzipped). On a 30 s capture of the same benchmark the index builds in about
  6 s and later queries take about 45 ms; `index findings` takes 0.15 s.
- Opening that index in the browser over byte ranges: overview in 0.48 s
  (235 KB read), the tracks of an 11.3 s frame in 0.52 s (4.07 MB), and all
  2,929 instances of one scope in 0.72 s (134 KB), measured on localhost.

## 0.3.0 - 2026-08-07

### Added

- A supported `@ue-shed/utrace-parser-wasm/node` entry that initializes the
  bundled WebAssembly bytes from the package filesystem without
  `fetch(file://...)`.
- A turnkey `utrace-parser-wasm dashboard` subprocess CLI with atomic
  output-file publication, machine-readable diagnostics, and distinct failure
  exit codes.
- Packed-package Node consumer tests covering initialization, dashboard output,
  manifests, browser and Worker exports, package contents, and CLI failure
  behavior.
- An optional Node/Bun/native real-trace benchmark with explicit fixture skips,
  stage timings, memory reporting, output size, and SHA-256 verification.

### Changed

- Document browser, threaded-browser, Node, Bun, and native runtime tradeoffs.
- Clarify that `DashboardOptions` bounds output selection rather than choosing
  serial or parallel execution.
- Keep schema version 2 and the existing dashboard semantics unchanged.

### Performance

- On the 65.5 MB Funguys capture, Node 26.5 completed the raw WebAssembly call
  in about 2.22 seconds and the public CLI in about 2.40 seconds, versus about
  1.73 seconds for the native serial CLI.
- Bun 1.3.13, 1.3.14, and 1.4.0-canary.1 all required approximately 42 seconds
  for the same cold WebAssembly call. Stage instrumentation localized most of
  the discrepancy to final dispatch, provider aggregation, and serialization.
- Node, Bun, and native output matched the 10,428,903-byte reference dashboard
  SHA-256 `de496867f675bad98db00d55f2b1c0ef386bd36ce331bc184dd4b079b99571b6`.

Detailed runtime measurements are recorded in
[`docs/node-wasm-runtime-2026-08-07.md`](docs/node-wasm-runtime-2026-08-07.md).

## 0.2.0 - 2026-08-07

### Added

- Exact paged CPU timeline indexing, built eagerly during progressive trace
  ingestion and retained for frame-bounded browser queries.
- Exact retained GPU timeline queries.
- Optional per-trace-thread parallel CPU aggregation through the
  `utrace-parallel` feature.
- Automatic single-thread WebAssembly fallback in the repository web viewer
  when cross-origin isolation or `SharedArrayBuffer` is unavailable.

### Changed

- Stream event dispatch without duplicating raw payloads on the hot path.
- Use dense event lookup tables and cached CPU metadata attribution during
  aggregation.
- Keep schema version 2 and the existing JSON output contract.

### Performance

- On the 259.6 MB real-trace benchmark, native parallel aggregation reduced
  end-to-end processing from roughly 12.6 seconds to 11.6 seconds with about
  66 MiB additional peak memory.
- In the embedded-browser single-thread fallback, the same capture parsed in
  24.3 seconds; a representative frame-bounded query completed in 1.5 ms.

Detailed measurements and rejected experiments are recorded in
[`docs/utrace-performance-experiments-2026-08-07.md`](docs/utrace-performance-experiments-2026-08-07.md).
