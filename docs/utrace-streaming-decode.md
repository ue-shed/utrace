# UTrace True Streaming Decode Design

Status: **Implemented (M1–M4)** in `0.6.0`.

- **M1 (`src/utrace_transport.rs`):** `stream_trace`, `PacketEventSink`, `StreamedNormalEvent`, and `StreamTraceOptions` provide a reusable forward-only packet framer using `StreamBuffer::DiscardTail`, reusable `lz4_scratch`, and `SerialDispatchPreparation`.
- **M2 (`src/utrace_digest/streaming.rs`):** Two-pass streaming digest (plus targeted Pass 3 only on threads with unclosed CPU scopes) with zero temp files; SHA-256 byte-identical to `0.5.0`.
- **M3 (`src/utrace_slice/streaming.rs`, `src/utrace_bundle.rs`):** Three-pass streaming slicer (Pass 0 important+prologue, Pass 1 `Scan` with compact 32-byte `DeferredGpuEvent`, Pass 2 `Rewrite` with per-thread `moved` merge in ascending `thread_id` order) with zero temp files; `slice.utrace` is SHA-256 byte-identical to `0.5.0`.
- **M4 (`src/utrace_monotonic_timeline.rs`, `src/utrace_index/build.rs`):** Window-culled `CpuMonotonicTimelineBuilder` discards out-of-window pages during construction while preserving balanced stack transitions (`Begin`/`End`) across culled pages; `slice.utidx` is SHA-256 byte-identical to `0.5.0`.
- **Verified on 822 MB `fgs_benchmark.utrace`:** bookmarks-only `index build` in 4.85 s (11.4 MiB private heap), `utrace bundle` in 42–57 s (<1.0 GiB private heap, zero temp files), and windowed lossy `slice.utidx` in 62.3 s (1.62 GiB private heap, 51.89 MiB output).

## Context

Task A moved decoded per-thread UTrace streams out of the heap into OS temporary
files (`StreamStorage::TempFiles` in `src/utrace_streams.rs`), with a
forward-only `DiscardTail` fast path for bookmarks-only index builds. That keeps
peak RSS bounded on native builds and removes the 1 GiB decoded-stream ceiling
while keeping the browser/wasm memory cap intact.

Even with file-backed streams, however, `utrace bundle`, `utrace digest`,
`utrace slice`, and full `utrace index build` still materialize the entire
decompressed per-thread byte stream on disk (often 1.4x–2x the compressed
`.utrace` size) before provider passes run. For multi-gigabyte captures, disk I/O
and temp space still scale linearly with trace length.

The long-term fix is a **true streaming decode**: one forward pass over the
`.utrace` packet stream with bounded memory per thread, never materializing
complete per-thread streams in memory or on disk.

---

## Why Packets Cannot Simply Be Parsed Independently

In Unreal Engine Protocol 5+, packets from different threads interleave in the
`.utrace` file, and a single event (or auxiliary payload) can span packet
boundaries on its thread. Meanwhile:

- Thread 0/1 (`Important` streams) carry `$Trace.NewEvent` declarations needed
  to frame events on threads `>= 2`.
- Normal threads (`>= 2`) carry synced events with 24-bit wrapping serial
  numbers (`TraceSerial`) used by `utrace_dispatch` to reconstruct global event
  ordering across threads.

A true streaming decoder therefore needs a **resumable per-thread framer** with a
small carry-over buffer (similar to `StreamBuffer::DiscardTail` today) plus
explicit handling for cross-thread ordering where required.

---

## 1. What Needs a Whole Stream (or Two Passes) Today

Not every consumer can run in one strictly forward pass without changing its
algorithm or accepting a second pass over the input file:

| Consumer | Location | Why it currently needs complete streams | Streaming / bounded-memory path |
| --- | --- | --- | --- |
| **Serial dispatch origin** | `src/utrace_dispatch.rs` (`serial_origin_from_streams`, `dispatch_normal_events_with_hint`) | 24-bit wrapping serials need the global wrap origin before merging threads in serial order; `dispatch_normal_events_with_hint` also maintains a priority queue across all thread cursors. | `ProgressiveDashboardSession` already computes `SerialDispatchPreparation` during packet decode (using a fixed 2 MiB bitmap), which eliminates the origin pre-pass. True single-pass merge still requires either bounded lookahead buffering per thread or consumers that do not require global serial order. |
| **CPU parallel timeline & aggregation** | `src/utrace/cpu_parallel.rs` (`build_timeline`, `aggregate`) | Fans out per-thread slices across `rayon` workers after all packets are decoded; `aggregate` also expects a complete `CpuMetadataCatalog` and `BatchContext` per batch. | In streaming mode, decode packets on the reader thread and dispatch complete decompressed thread chunks/batches to worker queues (bounded channels per thread or sharded by `thread_id % workers`). |
| **CPU metadata catalog** | `src/utrace/cpu_metadata_catalog.rs` (`collect_cpu_metadata_catalog`) | `CpuProfiler.Metadata` events are unsynchronized and can arrive *after* a `CpuProfiler.EventBatchV3` that references their `metadata_id` in dispatch order. | Either (a) keep `CpuTimerRef::Metadata(id)` unresolved during the forward pass and resolve against the completed `FxHashMap<u32, MetadataRecord>` at `finish` (already how `CpuMonotonicTimelineBuilder` and `utrace_digest/scopes.rs` work for specs/metadata), or (b) do a lightweight two-pass read over the mmap'd `.utrace` file. |
| **Trace slicer & packet writer** | `src/utrace_slice.rs`, `src/utrace_slice/cpu.rs`, `src/utrace_slice/writer.rs` | Pass 1 scans all events to decide which scopes/events overlap the target windows and renumbers serials (`SerialRenumbering`); Pass 2 re-reads every thread stream in physical order to re-encode kept records and move metadata definitions to the front. | Inherently two-pass over the capture: Pass 1 can stream directly from the `.utrace` file (discarding raw bytes while building the compact `RecordBits` + `ThreadPlan` bitsets), and Pass 2 can stream from the `.utrace` file a second time to emit `slice.utrace`. Zero temp stream files required! |
| **Unclosed CPU scope stripping** | `src/utrace_digest.rs` (`reaggregate_threads_without_unclosed`), `src/utrace_monotonic_timeline.rs` (`strip_unclosed_scopes`) | Whether a CPU scope `Begin` has a matching `End` is only known at thread EOF. | `ThreadTimeline::strip_unclosed_scopes` already works on finished pages without re-reading raw streams. For `utrace_digest`, a streaming pass can defer self-time on `OpenScope` (already done in Task A2) and only re-stream affected threads from the `.utrace` file if a thread hits `MAX_STACK_DEPTH` or same-name nesting with unclosed scopes. |
| **Digest window selection before slicing** | `src/utrace_bundle.rs` (`build_bundle_with_config`) | `slice_trace` needs the `digest.windows` chosen after all Game frames and regimes are analyzed. | Two streaming passes over the mmap'd `.utrace` file: Pass 1 builds the digest (frames + annotations + CPU scope aggregates) with zero temp files; Pass 2 runs the slicer on `digest.windows`. |

---

## 2. What Could Stream Today (Zero Retained Thread Streams)

Several consumers already only need per-thread forward framing and bounded state:

1. **Bookmarks & Logs (`utrace index build --no-dashboard --no-digest --no-scopes --window 0:1`)**
   - **Already streaming as of Task A!** `ProgressiveDashboardSession::new_bookmarks_only`
     uses `StreamBuffer::DiscardTail` on all normal threads (`thread_id > 1`),
     collecting `Misc.BookmarkSpec` and `Misc.Bookmark` live and discarding
     parsed bytes immediately.
2. **Frame timing (`Misc.BeginFrame` / `Misc.EndFrame`) and live GPU work**
   - Already decoded incrementally in `ProgressiveDashboardSession::decode_normal_frame_events`
     via `LiveEventKind`.
3. **Inventory (`TraceInventory`)**
   - Already accumulated incrementally in `ProgressiveDashboardSession`
     (`inventory_observed`, `inventory_known_observed`, `inventory_samples`).
4. **Digest CPU aggregates (`utrace_digest/scopes.rs`)**
   - `ScopeAggregator` is strictly per-thread! Its `ThreadAggregate` state is
     independent across threads and does not require global serial ordering for
     `CpuProfiler.EventBatchV3` (only `Metadata` resolution at `finish`, plus
     knowing `segments` bounds from Game frames).
   - If the range/regimes are known up front (or computed in a fast frame-only
     streaming pass), `ScopeAggregator` can consume `EventBatchV3` directly from
     per-thread carry-over buffers with O(threads * stack_depth) memory.
5. **Eager CPU monotonic timeline (`ProgressiveCpuTimelineDecoder`)**
   - Already wired into `ProgressiveDashboardSession` for non-parallel builds!
     It decodes `CpuProfiler.EventBatchV3` incrementally as packets arrive,
     requiring only per-thread `normal_scope_cycles` and `prologue`.

---

## 3. How Task A's Abstraction Grows into Streaming

Task A introduced `src/utrace_streams.rs` with three `StreamBuffer` variants:

- `StreamBuffer::Memory(Vec<u8>)` — wasm and unit tests (retains full stream).
- `StreamBuffer::TempFile(TempFileStreamBuffer)` — native CLI (spills to OS temp
  file, retains small `tail` for incremental parsing, mmaps on `finish`).
- `StreamBuffer::DiscardTail(DiscardTailStreamBuffer)` — forward-only streaming
  (retains only the unconsumed event carry-over bytes and drops them on
  `advance_cursor`).

Growing this into a full streaming architecture is incremental and low-risk:

1. **Extract a reusable `PacketStreamDecoder` (transport layer)**
   - Factor packet framing, LZ4 decompression (with reusable `lz4_scratch`),
     `StreamBuffer::DiscardTail`, `bootstrap_registry`, `normal_layouts`, and
     per-thread `normal_scope_cycles` out of `ProgressiveDashboardSession` into
     a small `src/utrace_transport.rs` driver:
     ```rust
     pub(crate) trait PacketEventSink {
         fn on_important_event(&mut self, thread_id: u16, event: &EventTypeInfo, data: &[u8]) -> Result<(), TraceError>;
         fn on_normal_event(&mut self, thread_id: u16, view: StreamedEventView<'_>) -> Result<(), TraceError>;
     }
     ```
   - `ProgressiveDashboardSession` becomes a consumer of `PacketStreamDecoder`
     (keeping `Memory`/`TempFile` only when a caller needs `DecodedStreams`,
     such as wasm progressive snapshots or `utrace inspect`).

2. **Stream-first `utrace digest` (two fast streaming passes, zero temp files)**
   - Pass 1 (lightweight, ~0.5–1 s on 800 MB): stream with `DiscardTail` to
     collect frames, bookmarks, prologue, thread info, log points, and
     `CpuProfiler.Metadata` (skipping `EventBatchV3` payload decoding entirely).
     Compute `range`, `segments`, `regimes`, and `outliers` probes.
   - Pass 2 (CPU only): stream with `DiscardTail` to feed `EventBatchV3`
     directly into `ScopeAggregator` (optionally sharding complete batches to
     `rayon` workers by `thread_id`).

3. **Stream-first `utrace slice` (two streaming passes, zero temp files)**
   - Pass 1: stream with `DiscardTail` into `Scan` to build `ThreadPlan`
     bitsets and `SerialRenumbering`.
   - Pass 2: stream with `DiscardTail` into `Rewrite` to emit `slice.utrace`.
   - `utrace bundle` then runs Digest Pass 1 + Digest Pass 2 + Slice Pass 1 +
     Slice Pass 2 (or combines Digest Pass 1 + Slice metadata scan) over the
     memory-mapped `.utrace` input with **zero temp files** and **O(1) memory
     relative to trace length**.

4. **Stream-first `utrace index build`**
   - For windowed builds (`--window A:B`), pass the window bounds into the
     streaming CPU timeline decoder so pages outside `[A, B)` are never even
     encoded or retained in memory.
   - For full-trace builds, stream `EventBatchV3` directly into
     `ProgressiveCpuTimelineDecoder` (or per-thread sharded workers) with
     `DiscardTail`, eliminating the temp-file staging step altogether.

---

## 4. Rough Size of the Work

| Milestone | Scope | Effort | Risk |
| --- | --- | --- | --- |
| **M1: Extract `PacketStreamDecoder` + `PacketEventSink`** | Move packet framing, LZ4 scratch, `DiscardTail` carry-over, and `NormalEventLayout` dispatch out of `utrace_session.rs` into a shared streaming driver; keep existing `ProgressiveDashboardSession` API unchanged. | ~2–3 days | Low — `DiscardTail` and incremental framing already exist and are tested in Task A. |
| **M2: Streaming `digest`** | Implement the two-pass streaming `digest` (Pass 1: frames/annotations/metadata; Pass 2: `ScopeAggregator`), plus byte-identity verification against Task A on fixtures and real traces. | ~2–3 days | Low-Medium — must match serial dispatch order for annotations and `Metadata` redefinitions. |
| **M3: Streaming `slice` and `bundle`** | Adapt `Scan` and `Rewrite` in `utrace_slice.rs` to consume `PacketEventSink` directly instead of `DecodedStreams`, removing temp files from `bundle` and `slice`. | ~3–4 days | Medium — `utrace_slice` currently relies on `dispatch_normal_events_with` serial order in Pass 1 (`Scan::visit`); needs either a streaming serial-order reorder buffer or per-thread `Scan` with serial resolution. |
| **M4: Streaming `index build` (windowed + parallel)** | Feed `CpuMonotonicTimelineBuilder` and `GpuTimelineBuilder` directly from `PacketStreamDecoder` with optional window culling and worker-thread sharding. | ~3–5 days | Medium — parallel thread sharding must preserve deterministic page/spec/metadata ordering for byte-identical `.utidx` output. |

**Total estimate:** ~2–3 weeks of focused engineering, shippable incrementally
milestone by milestone without breaking wasm or any existing CLI/JSON contracts.
