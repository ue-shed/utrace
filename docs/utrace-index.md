# UTrace index (`.utidx`, format version 3)

An index is built once per capture and saved next to it. Questions about the
capture are then answered by reading only the parts of the index they need,
in milliseconds instead of re-parsing the capture. Readers accept only format
version 3. An index of another version is rebuilt (or rejected when it was
named explicitly). Code: `src/utrace_index/` and the page bridge
`src/utrace_monotonic_timeline/persist.rs`.

## Commands

Every query command takes a trace and just works:

```text
uasset utrace index info       <target>
uasset utrace index frames     <target> [--type game|rendering] [--longest <n>] [RANGE]
uasset utrace index intervals  <target> RANGE [--thread <id>] [--search <text>]
uasset utrace index overview   <target> [RANGE] [--thread <id>] [--limit <n>]
uasset utrace index timers     <target> RANGE [--thread <id>] [--search <text>] [--group-by identity|timer]
uasset utrace index instances  <target> SCOPE [RANGE] [--thread <id>] [--max-ancestors <n>]
uasset utrace index callers    <target> SCOPE [RANGE] [--thread <id>]
uasset utrace index tree       <target> RANGE [--thread <id>|--thread-name <name>]
uasset utrace index bookmarks  <target> [RANGE]
uasset utrace index logs       <target> [RANGE]
uasset utrace index gpu        <target> [--gpu-start <ts> --gpu-end <ts>] [--queue <id>]
uasset utrace index gpu-frame  <target> --gpu-frame <n>
uasset utrace index digest|dashboard|inventory <target>
uasset utrace index findings   <target>
uasset utrace index build      <trace> [-o <index>] [--codec deflate|lz4|none]
                              [--no-dashboard|--slim-dashboard] [--no-digest]
                              [--window <start>:<end> ... | --auto-windows]
                              [--no-scopes] [--page-merge <n>] [--row-cap <n>]
                              [--min-scope-us <x>] [--time-resolution-us <x>]
uasset utrace index verify     <trace> [--scope <name>]... [--max-frames <n>]
                              [--min-scope-us <x>] [--time-resolution-us <x>]
```

RANGE is `--frame <n>`, `--longest-frame`, `--start-cycle/--end-cycle`,
`--window <start>:<end>` (cycles, the form `utrace digest` prints for its
windows and findings) or `--start-ms/--end-ms` (milliseconds from the first
CPU event). `--frame` takes the trace's own frame number as listed by
`frames`, not the digest's position in its analysis range; use a digest
window to go from a finding to a query. SCOPE is
`--scope <exact name>`, `--scope-contains <text>` or `--spec-id <id>`.
Results are bounded (`--limit`, default 20), say when they were truncated,
and report in JSON the range requests, round trips, bytes and phase timings
the query used (`io`).

### No setup step

A trace target uses `<trace>.utidx` when it is fresh. When it is missing,
stale, damaged or of another format version, the command builds it first and
says so on stderr, with the reason and the build time; JSON output then
carries a `built` object. When the trace's directory cannot be written, the
index goes to a per-user cache directory instead:

- `$UASSET_INDEX_DIR` when set;
- otherwise `%LOCALAPPDATA%\uasset\utrace-index` on Windows, and
  `$XDG_CACHE_HOME/uasset/utrace-index` (or `~/.cache/uasset/utrace-index`)
  elsewhere;

named `<trace file name>-<hash of the trace's absolute path>.utidx`. Lookups
try next to the trace first, then the cache.

An explicit index (a `.utidx` target, or `--index <path>`) is never rebuilt:
a stale or unreadable explicit index is an error (exit code 8 for stale).

### Range semantics

Every query uses one rule: a scope `[begin, end]` overlaps the half-open
range `[start, end)` when `begin < end_cycle && end > start_cycle`. Scopes
still open at the range end are reported clipped to it (or, without a range,
at the trace end). Point events (bookmarks, logs) are in range when
`start <= cycle < end`. Without a range, instance and caller queries cover
every instance, including empty ones at the trace's first cycle.

Builds use raw DEFLATE by default. Choose `--codec lz4` for LZ4 blocks
or `--codec none` (`--no-compress`) for raw storage. The default dashboard
includes CPU summaries used by the web panels. `--slim-dashboard` leaves its
`cpu.threads`, `cpu.scopes` and `cpu.specs` arrays empty. `--no-dashboard`
omits the section and the capture panels backed by it. The index timeline,
scope, and GPU queries remain available with either option.

### Windowed indexes

Pass repeatable `--window <start_cycle>:<end_cycle>` flags to keep detail in
specific half-open cycle ranges. The builder sorts the windows and merges
overlapping or touching ranges. `--auto-windows` takes the whole-capture
digest's selected windows and requires a digest with at least one window.
Use either explicit windows or digest selection for a build.

`index info` reports `kept_windows`. An empty array means the index covers its
entire source trace. A windowed build preserves whole-capture frames, digest,
inventory, bookmarks, and any requested dashboard. It stores overlapping CPU
scopes with their original enter and leave cycles, log messages inside the
windows, and the GPU intervals described below. Interval, overview, timer,
call-tree, and log queries have the same data within each retained window as
a full build. The overview's source and optional approximate count depend on
the stored page and level layout.

GPU timestamps are compared with the windows only on queues whose intervals
mostly start inside the CPU capture's cycle range, the sign that the queue
shares the CPU clock. Every interval of any other queue is kept. On a queue
that shares the clock, an interval is kept when it overlaps a window or a CPU
frame that overlaps a window, so a frame's GPU work stays even when it runs
after the window. GPU frames are kept whole: once one interval of a GPU frame
is kept, all of them are, and `gpu-frame` for a kept frame matches a full
build. CPU frame numbers count frame markers and GPU frame numbers come from
the GPU profiler, so frames are matched by time, not by number.

`--no-scopes` saves space by omitting `ScopeBlobs`, `ScopeDirectory`,
`PostingsDirectory`, and `PostingsData`. Instance and butterfly queries
return `not_found` with a message identifying the missing scope tables.
Timeline queries, including timer stats and call trees, still use CPU pages.

### Lossy indexes

Two opt-in build flags shrink the CPU pages, which are most of an index
(41.6 of 49.6 MB on the Hex 30 s benchmark). Both take microseconds, with
decimals (`0.5`), and need a trace that records its cycle frequency; they are
converted to cycles (rounded to nearest) with it. Without them the build is
exact and byte-for-byte the same as before they existed, as is a build whose
values round to one cycle of resolution or to a zero minimum.

- `--min-scope-us <x>` drops every CPU scope that ended and lasted less than
  `x` (measured on exact cycles). A child is never longer than its parent, so
  whole short subtrees go and nesting stays balanced; scopes that never ended
  are always kept.
- `--time-resolution-us <x>` stores every CPU timestamp rounded down to a
  multiple of `x`. Page cycle columns then store deltas in units of `x`.

They combine with each other and with windows (`--window`, `--auto-windows`)
and `--no-scopes`. Windows choose scopes by their source cycles, before
rounding, so a stored scope may lie just outside a window once rounded and a
scope outside every window is never stored. `uasset utrace index verify` accepts both flags and checks
a lossy index against the in-memory timeline after the same reduction, and,
independently of that code, the stored intervals against the exact timeline
filtered and rounded directly, every scope's elided totals against the
exact timeline, and the elision summaries (below) against the exact
timeline.

What stays exact: frames, bookmarks, logs, GPU intervals, the embedded
digest, dashboard and inventory (all computed before the reduction), and the
manifest's source counts (`begin_count`, `completed_scope_count`).

What changes: interval queries (`intervals`, `overview`), the call tree
(`tree`) and the timeline's deep zoom no longer see elided scopes, so their
time shows as their parent's self time, and every CPU cycle they return is
rounded down. Range `timers` add the elided scopes back from the elision
summaries as estimates (below). Scope tables (`instances`, `callers`) list
stored instances only, but keep, per timer, the count and total exact
duration of its elided instances (`elided_instance_count`,
`elided_duration_cycles` on the result's `scope`, omitted when zero; text
output adds "N more under the minimum elided"): the whole capture's from the
scope records, or with a range or thread the range's from the summaries. A
timer whose every instance was elided keeps its name and its record, so it
is still found by name with `instance_count` 0. With kept windows, only
elided scopes overlapping a window are counted. The manifest (`index info`)
tells a viewer what was reduced (an exact index prints `detail: exact`):

- `cycle_quantum`: stored cycles are multiples of this (at least 2); absent
  when exact. The manifest's `begin_cycle` is rounded down like every stored
  cycle.
- `scope_elision.min_cycles`: scopes shorter than this many cycles were
  dropped ("scopes under N us elided", with `cycle_frequency`), and
  `scope_elision.elided_scope_count` how many.

Measured on the Hex 30 s benchmark (10 MHz clock, 23,976,131 CPU scopes,
DEFLATE). Builds with `--min-scope-us` include the elision summaries
(below), which add 0.75 MB to the full-capture builds:

| Build | Index | Pages | Summaries | Scopes stored |
| --- | --- | --- | --- | --- |
| exact | 49.57 MB | 41.57 MB | - | 23,976,131 |
| `--min-scope-us 5` | 26.58 MB | 19.45 MB | 0.75 MB | 8,329,732 |
| `--time-resolution-us 1` | 36.18 MB | 28.39 MB | - | 23,976,131 |
| both | 20.69 MB | 13.63 MB | 0.75 MB | 8,329,732 |
| both, `--auto-windows --slim-dashboard` | 3.94 MB | 1.98 MB | 0.15 MB | 1,124,158 |

#### Elision summaries

A build with `--min-scope-us` stores, for every stored CPU page, a summary of
the scopes it dropped there, keyed by spec id:

- dropped: per spec, the count, total inclusive time and total self time
  (inclusive minus its direct children, which are dropped too) of dropped
  scopes attributed to the page;
- hidden: per spec of the nearest kept enclosing scope, the time of its
  directly dropped children, which the stored pages show as that scope's
  self time. Dropped scopes with no kept enclosing scope add nothing here.

Times are exact cycles (before `--time-resolution-us`). A dropped scope is
attributed by its (quantized) begin cycle to the last stored page of its
thread beginning at or before it, or, when it falls in a gap after that
page's end (a window or idle-gap cut), to the next page. The attribution
runs after paging, so summaries align one-to-one with the stored pages for
any `--page-merge`, gap split or window. With kept windows only dropped
scopes overlapping a window are summarized, as for the elided totals. Known
limitation: when a thread stores no page in a window, that window's dropped
scopes on the thread are attributed to its page in a neighbouring window, so
a range over that other window counts them (whole-capture and whole-thread
totals are unaffected). A thread whose every scope was dropped keeps no
page, so its dropped scopes appear only in the whole-capture scope totals
(3 of 15.6 million on the Hex benchmark); `verify` reports how many. So do
dropped zero-length scopes at the capture's first (stored) cycle, which no
range statistic counts, since every whole-capture range starts there.

How queries use them:

- `timers` over a range: for the pages of the selected threads whose cycle
  span overlaps the range, each dropped row adds its count (to
  `overlap_count` and `begin_count`), inclusive and self time to its timer,
  and each hidden row comes off its timer's self time. A page only partly
  inside the range contributes the fraction of its cycle span inside it.
  A timer known only from summaries is listed with its name, and `--search`
  matches it by name. With `--group-by identity`, dropped scopes of metadata
  timers are added to the plain spec row (summaries are keyed by spec), and
  hidden time comes off every row of the spec in proportion to its self
  time. The result then has `approximate: true` (omitted otherwise); text
  output says "approximate". Over the whole capture or a whole thread
  nothing is prorated, so counts and inclusive times equal the exact
  timeline's except for timestamp rounding of the kept scopes.
- `instances` and `callers` with a range or thread: `elided_instance_count`
  and `elided_duration_cycles` come from the same pages' summaries,
  prorated likewise, with `elided_approximate: true` when any page was
  prorated (text output says "about N more").
- `intervals`, `overview` and `tree` do not read them; the call tree still
  shows dropped time as its parent's self time.

Prorating assumes dropped scopes are spread evenly over a page's cycle
span, so a range much shorter than its threads' pages is the weakest case:
lossy pages keep 8,192 entries of what is left and can span much longer than
exact ones (0.18 s on average on Hex's GameThread, 0.79 s on its RHIThread).
On Hex with 5 us / 1 us, the steady-combat range (38 s) on GameThread has
seven sampled timers' counts within 0.5% and self times within 5%,
and `verify`'s sub-ranges (frames and seconds-long ranges) have summed
errors of 0.7% of counts and 0.06% of self time; a 0.37 s slice of an
RHIThread timer recovers 55% of its elided calls.

Storage: a region (`ElisionSummaries`) of blocks of consecutive page
ordinals, closed at about 64 KiB raw and compressed with the blob codec,
and a directory section (`ElisionDirectory`: first page ordinal u32, page
count u32 and blob reference per block, blocks covering every page in
order). A block's raw bytes are its pages' summaries in order, each
column-wise: dropped row count and hidden row count (varints), then the
dropped rows' spec deltas (strictly increasing, the first from 0), counts
minus one, inclusive cycles and children cycles (inclusive minus self), then
the hidden rows' spec deltas and cycles, all varints. A separate region,
rather than a tail on each page body, keeps interval and overview queries,
which load pages and never need summaries, from fetching or inflating them,
and lets the codec compress across many pages' similar columns at once (on
Hex, 1.09 MB raw becomes 0.75 MB in 17 blocks). The small directory is read
with the spec catalog and page directory, so range timer statistics take one
extra round (the summary blocks) over an exact index. Exact builds, and
builds with only `--time-resolution-us`, have neither section.

## Layout

```text
header    16 B   "UTRCIDX\0", format version u32 (3), flags u32
regions   ...    CPU pages; elision summaries (lossy only); metadata blocks; scope
                 blocks; overview chunks; GPU pages
sections  ...    catalogs, directories and tables, each read whole
manifest  ...    checksum u64, then source identity, timeline facts, section
                 table, thread table, overview levels, kept windows, and for
                 lossy builds only the detail reduction
trailer   32 B   manifest offset u64, region length u32, flags u32,
                 format version u32, page layout version u32, "UTRCIDXE"
```

The trailer keeps the format version at the same distance from the end as
versions 1 and 2 did, so old indexes are recognised without being parsed. Opening
reads the trailer and the manifest: two requests, about 5 KB on real
captures, and no section, blob or page.

The optional trailing manifest table starts with a u32 window count followed
by pairs of u64 start and end cycles. The reader accepts up to 4,096 sorted,
disjoint, nonempty ranges. Earlier v3 indexes without the table decode with
an empty `kept_windows` array.

Lossy builds append three u64 fields after the window table: the cycle
quantum (1 to 2^40, 1 meaning exact), the minimum scope duration in cycles (0
meaning none) and the number of elided scopes (0 without a minimum). Exact
builds end at the window table, so a manifest without these fields is exact.

A 24-byte blob reference contains a u64 offset, u32 stored length, u32 raw
length, and u64 checksum. Equal lengths indicate raw storage. A shorter
stored length uses the manifest's u16 blob codec, immediately after
`scope_row_cap`. Whole sections have individual codec fields and store the
same checksum. Codec values are 0 for raw, 1 for LZ4 block, and 2 for raw
DEFLATE (RFC 1951). The checksum is word-at-a-time: each
8-byte step is a bijection of the state, so any change confined to one word
always changes it.

### CPU pages

A page holds 8,192 enter/leave entries of one thread (the in-memory
timeline's page by default), with `--page-merge` combining consecutive pages.
Page cuts at window edges and at forward jumps of at least 1.5 seconds when the
cycle frequency is available take precedence over merging. Each cut carries
forward the live stack. The version-3 page header contains the version byte, six u32 fields
(entry count, begin count, stack depth, cycle column byte length, timer
palette count and metadata pair count), then a flags byte. The body stores
the open stack at the page start, metadata-to-spec pairs, the begin bitmap,
and the metadata bitmap when flag bit 1 is set.

The first cycle comes from the directory. Later cycles are varint deltas
from the previous cycle. Flag bit 0 selects unsigned deltas for monotonic
pages. Other pages use signed zigzag deltas. Signed deltas use the
two's-complement difference, allowing the full u64 timestamp range. When the
manifest has a cycle quantum `q > 1`, every cycle on the page and its
directory begin cycle are multiples of `q`, and the column stores each delta
divided by `q` (`(cycle - previous) / q` for unsigned pages, the zigzag delta
of `cycle / q` from `previous / q` otherwise); the open stack keeps absolute
cycles. Readers reject a begin cycle that is not a multiple and deltas that
overflow when scaled back.
After the cycle column, the page stores timer IDs as varints in a local
palette. Begin entries store one-byte palette indices for up to 256 IDs,
or varint indices for larger palettes. The metadata bitmap is omitted on
pages with no metadata timers, including the initial stack. Decoding
yields an in-memory `Page` for the regular range and timer queries.

The page directory (56 B per page) gives each page's begin and end cycle,
blob, entry and begin counts and stack depth, threads concatenated in thread
order, so a time range maps to pages without scanning.

### Catalogs

- `SpecCatalog`: IDs and names referenced by stored CPU page entries, page
  checkpoints, and GPU intervals, sorted by ID and read with the page directory.
- `MetadataBlocks` (region) and `MetadataBlockIndex`: metadata id, scope id
  and rendered name for metadata referenced by stored CPU pages, in blocks
  of about 32 KB. A query reads only the blocks
  holding the metadata ids its result rows show, or, for a text search, the
  ids on the pages it loaded.

### Scopes

- `ScopeDirectory` records each block's first spec ID, last spec ID, row count
  and blob reference. Each block can hold up to 64 scopes. A scope query
  reads the block itself, whose records contain a spec ID delta, payload
  length, and scope payload.
- Each scope payload holds its instance count, total and direct-children
  time, up to 32 longest instances, and its callers and callees (count and
  time per edge) over the stored CPU scopes. When the manifest records a
  minimum scope duration, the count and flags byte are followed by the
  elided instance count and their total cycles; such a payload may have an
  instance count of 0 when its elided count is not.
- A nonzero `--row-cap` stores every instance for scopes up to the cap.
  Instance rows store thread, begin, duration, depth, caller, children time,
  and flags, ordered by begin cycle, thread, and depth. When there are at
  most 32 rows, the reader derives the longest list from those rows.
  Range and thread questions about them read no pages, except the page or
  two where each *listed* instance begins (for its chain of enclosing
  scopes), and, for callees in a range, the pages of instances that have
  children.
- Scopes without instance rows keep page postings (`PostingsDirectory`,
  `PostingsData`). This is the default (`--row-cap 0`). Postings list
  the pages where they begin or are open at the page start. Every instance,
  and every direct child of one, closes in such a page.

### Overview levels

Level `k` holds every interval at least `threshold_k` cycles long (chosen
from a duration histogram so the levels hold about 1/256, 1/4096, ... of all
intervals) plus every interval that never ended, sorted by begin in chunks
with their maximum end. An overview of a range with limit `L` tries levels
from the coarsest: if at least `L` of a level's intervals overlapping the
range are visible inside it for at least the level's threshold, the `L`
longest visible intervals are among them, because any interval missing from
the level is shorter than the threshold. Otherwise it tries the next level,
and finally the range's pages.

**The overview is exact**: its result equals the in-memory
`query_overview` (under the half-open rule) in every case, including the
total `interval_count`, which comes from per-page closing counts in the
directory plus a walk of at most the two pages cut by the range boundaries
per thread. What varies is only the cost: wide ranges read a bounded number
of level chunks (proportional to the answer, not the range); narrow ranges
and text searches read the range's pages.

### Other sections

- `Frames`: every frame (number, type, begin, end) with the GPU work
  submitted during it (count and cycles).
- `Bookmarks`, `LogPoints`, `LogMessages`: every source bookmark and the
  stored log messages with category, verbosity, format string and rendered
  arguments. The log point catalog includes only points used by those messages.
- `GpuPages` (region), `GpuDirectory`, `GpuNames`, `GpuFrames`: every GPU
  interval retained from the dashboard pass, in or out of a GPU frame, per queue
  and sorted by start timestamp, with range queries in the trace's GPU
  timestamp domain and per-frame queries equal to the in-memory GPU index.
  GPU page columns follow the row count and flags. They store record
  sequence deltas, start deltas anchored at the directory's first start,
  end deltas relative to starts, and optional duration deltas relative to
  the nonnegative timestamp span. The kind is a bitmap, spec and name IDs
  are varints, and frames use value/run-length varint pairs. Duration delta
  bytes are present only when flag bit 0 is set. GPU name indices are compact
  and reference only names used by stored intervals.
- `Digest`, `Dashboard`, `Inventory`: the `uasset utrace digest` output, the
  dashboard object the web panels read, and the inventory, as JSON read
  only on request.

## Staleness

The manifest records the source length, its FNV-1a over every byte (the same
fingerprint the `timeline index` sidecar uses), and an FNV-1a over the length
and 17 evenly spaced 4 KiB windows. Queries compare the sampled hash with
the trace (about 68 KiB read), or every byte with `--source-check full`. The
sampled check misses an edit that keeps the length and changes no sampled
window; `full` catches any change.

## The range-request interface

The reader never assumes the index is in memory. Every byte goes through a
`RangeSource` (`read_range`, and `read_ranges` for ranges needed together,
one round trip). `FileSource`, `MemorySource` and `CountingSource` (which
counts requests, round trips and bytes) are provided.

For callers that fetch bytes themselves, such as a browser using HTTP range
requests or `File.slice`, `IndexSession` performs no I/O:

```rust
let mut session = IndexSession::new(index_len);
loop {
    match session.run(&IndexRequest::Overview(query.clone()))? {
        Step::Done(response) => break response,
        Step::Need(ranges) => {
            for range in ranges {
                // fetch range.offset .. range.offset + range.len
                session.supply(range.offset, bytes);
            }
        }
    }
}
```

`run` opens the index on first use, then either answers or returns the byte
ranges its next stage needs; the same request is run again after supplying
them. Each round advances one dependent stage (catalog and page directory,
then blobs or postings, then pages, then names), decoded catalogs stay
cached for later requests, and supplied bytes are released when a request
finishes. `IndexRequest` covers every query above, and `IndexResponse` is
serializable to JSON. A typical request takes 2 to 4 rounds; the verifier
drives every kind of request through a session and compares the answers
with the direct reader.

## Safety

Every count read from the index is checked against format limits and the
bytes remaining before allocating; blobs and sections are checksummed; the
manifest is checksummed. Truncated or damaged indexes produce errors, never
panics (see `src/utrace_index/tests.rs`).

## Reading an index in the browser

The web run view (`/utrace/run?index=<url>`, or a local `.utidx` chosen in
the page; see [`utrace-run-bundle.md`](utrace-run-bundle.md#web-run-view))
reads an index without the capture and without downloading the whole index.

**WASM module.** `IndexSession` is bound in `src/wasm_index.rs` as
`UtraceIndexSession` (`run(request_json)`, `supply(offset, bytes)`,
`release()`, `stats()`), built as its own module (feature `wasm-index`,
`web/src/generated/wasm-index`). Index views load it instead of the trace
parser, and visitors who never open an index never download it. Requests
are JSON with a `kind` (`manifest`, `frames`, `overview`, `intervals`,
`timer_stats`, `instances`, `butterfly`, `bookmarks`, `logs`,
`gpu_intervals`, `gpu_frame`, `digest`, `dashboard`, `inventory`) and the
fields of the matching query; answers are `{"type":"need","ranges":[...]}` or
`{"type":"done","kind":...,"result":...}`. Embedded JSON sections are spliced
in as JSON, not re-escaped. Supplied bytes must lie inside the index, and one
request may hold at most 1 GiB of supplied bytes. Timer statistics need an
explicit range. The manifest answer adds `source_fingerprint` as
`fnv1a64:<hex>`, because a 64-bit hash does not survive a JSON number in
JavaScript.

**Byte source.** `web/src/lib/utrace-index/range-source.ts` reads ranges from
a `File` (`slice`) or a URL (HTTP `Range`). For each session round it drops
ranges it already holds, coalesces the rest (gaps up to 16 KiB over HTTP,
4 KiB locally, never across bytes it already holds, at most 16 MiB per
read), and issues the reads in parallel. It keeps a 96 MiB least-recently-used
cache, so a timer query after a track query for the same range reads nothing
new. Opening a URL reads the last 16 KiB with one suffix request, which
yields the size (from `Content-Range`) and usually the trailer and manifest.
A server that answers a range request with `200` and the whole body is
stopped at the headers with an error saying so (a whole body is accepted only
when it fits in that first 16 KiB). The source also refuses compressed
responses, a hidden `Content-Range` (cross-origin hosts must send
`Access-Control-Expose-Headers: Content-Range`), short reads, and an ETag
or Last-Modified that changes while the index is open. Each query has a byte
budget (24 MiB by default); over it, the query fails before reading more and
the page offers to load it anyway. Requests on one session run one at a
time in the Worker, and navigation or a new range aborts the reads of the
abandoned query.

**Timing workspace.** The workspace asks a `TimingDataProvider`
(`web/src/lib/timing-data.ts`) for range data: the WASM session that parsed a
capture or slice, or the index. The index provider answers tracks with the
overview query (the longest visible intervals with exact totals, from
overview levels for wide ranges and pages for narrow ones), so a 70 s range
reads a bounded number of level chunks. Zooming the tracks re-queries the
visible range and adds the shorter spans it can now show. Timer statistics
read every page of the range, so the budget applies to them. The **Scope**
panel (index only) lists a scope's instances longest first with their call
stacks, and its callers and callees, over the selected range or the whole
capture; an instance opens on the timeline. The capture-wide panels (frames
list, GPU, counters, memory, I/O, tasks, logs, capture) come from the
embedded dashboard, loaded on request. GPU work
is available per GPU frame through that panel; GPU intervals for a CPU range
are not shown, because GPU timestamps are not mapped to the CPU clock.

**Format v2 measurements.** Chromium on the same machine, index served by
`web/scripts/range-server.mjs` on localhost (no network latency), from
`web/e2e/utrace-index-real.spec.ts`. Times varied by up to 0.25 s between
runs (Hex overview 0.47 to 0.70 s); requests and bytes were identical every run.

| Step | Hex 30 s (index 85.9 MB) | MBResearch 120 s (index 233.5 MB) |
| --- | --- | --- |
| overview usable (from navigation) | 0.47 s, 4 requests, 235 KB | 0.47 s, 4 requests, 292 KB |
| longest frame's tracks | 0.51 s, 68 requests, 4.07 MB (an 11.3 s loading frame) | 0.53 s, 57 requests, 1.99 MB (2.4 s) |
| ... and its timer rows | +0.12 s, no further reads | +0.07 s, no further reads |
| a scope's instances over the whole capture | 0.70 s, 4 requests, 134 KB (`Multicast_BroadcastEnemyKilledEvent`, 2,929) | 0.89 s, 21 requests, 590 KB (`FEngineLoop::Tick`, 3,523) |
| the first finding's window | 0.52 s, 79 requests, 1.13 MB | 0.52 s, 61 requests, 825 KB |

For comparison, the run view on the Hex run bundle served from memory showed
its overview at 0.75 s and the worst-frame window's first tracks 0.75 s after
the click (slice fully parsed at 1.6 s), after downloading a 21 MB slice that
covers 5 windows; any other frame is not available there.

Run the measurement with `UTRACE_RANGE_LOCAL_ROOT=<directory holding the
index>` and `UTRACE_INDEX_REAL=<file name>` (optionally
`UTRACE_INDEX_REAL_SCOPE` and `UTRACE_INDEX_SCREENSHOTS=<directory>`), then
`npx playwright test e2e/utrace-index-real.spec.ts` in `web/`.
