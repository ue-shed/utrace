# UTrace index (`.utidx`, format version 2)

An index is built once per capture and saved next to it. Questions about the
capture are then answered by reading only the parts of the index they need,
in milliseconds instead of re-parsing the capture. Readers accept only format
version 2; an index of another version is rebuilt (or rejected when it was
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
uasset utrace index build      <trace> [-o <index>] [--no-compress] [--no-digest] [--page-merge <n>] [--row-cap <n>]
uasset utrace index verify     <trace> [--scope <name>]... [--max-frames <n>]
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

## Layout

```text
header    16 B   "UTRCIDX\0", format version u32 (2), flags u32
regions   ...    CPU pages; metadata blocks; scope blobs and scope directory
                 blocks; overview chunks; GPU pages
sections  ...    catalogs, directories and tables, each read whole
manifest  ...    checksum u64, then source identity, timeline facts, section
                 table, thread table, overview levels
trailer   32 B   manifest offset u64, region length u32, flags u32,
                 format version u32, page layout version u32, "UTRCIDXE"
```

The trailer keeps the format version at the same distance from the end as
version 1 did, so old indexes are recognised without being parsed. Opening
reads the trailer and the manifest: two requests, about 5 KB on real
captures, and no section, blob or page.

Every region item is a *blob*: offset, stored and raw length, and a 64-bit
checksum; it is LZ4 block compressed when that is smaller (`stored < raw`).
Whole sections carry the same checksum. The checksum is word-at-a-time: each
8-byte step is a bijection of the state, so any change confined to one word
always changes it.

### CPU pages

A page holds 8,192 enter/leave entries of one thread (the in-memory
timeline's page; `--page-merge` stores 2 or 4 of them per page): a page
layout version byte, the open stack at the page start, begin and metadata
bitmaps, zig-zag delta varint cycle and timer-id columns, and the scope id
each metadata timer on the page resolves to. Decoding yields the in-memory
`Page`, so range queries and timer statistics run the in-memory code over the
loaded pages, and no metadata catalog is needed to resolve them.

The page directory (56 B per page) gives each page's begin and end cycle,
blob, entry and begin counts and stack depth, threads concatenated in thread
order, so a time range maps to pages without scanning.

### Catalogs

- `SpecCatalog`: every scope id and name, read with the page directory.
- `MetadataBlocks` (region) and `MetadataBlockIndex`: metadata id, scope id
  and rendered name, in blocks of about 32 KB. A query reads only the blocks
  holding the metadata ids its result rows show, or, for a text search, the
  ids on the pages it loaded.

### Scopes

- `ScopeDirectory` is a block index over directory blocks stored with the
  scope blobs (256 scopes per block), so a scope query reads one small block.
- Each scope's blob holds its instance count, total and direct-children time,
  its 32 longest instances, and its callers and callees (count and time per
  edge) over the whole trace.
- Scopes with at most `--row-cap` instances (default 8,192) also store every
  instance: thread, begin, duration, depth, caller, children time, flags.
  Range and thread questions about them read no pages, except the page or
  two where each *listed* instance begins (for its chain of enclosing
  scopes), and, for callees in a range, the pages of instances that have
  children.
- Frequent scopes keep page postings (`PostingsDirectory`, `PostingsData`):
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
- `Bookmarks`, `LogPoints`, `LogMessages`: every bookmark with its rendered
  message; every log message with its category, verbosity, format string
  and the message rendered with its arguments.
- `GpuPages` (region), `GpuDirectory`, `GpuNames`, `GpuFrames`: every GPU
  interval the dashboard pass decodes, in or out of a GPU frame, per queue
  and sorted by start timestamp, with range queries in the trace's GPU
  timestamp domain and per-frame queries equal to the in-memory GPU index.
- `Digest`, `Dashboard`, `Inventory`: the `uasset utrace digest` output, the
  dashboard object the web panels read, and the inventory, as LZ4 JSON, read
  only on request. The dashboard is built with default dashboard options.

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
