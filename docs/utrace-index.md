# Experimental UTrace index (`.utidx`, format version 1)

**Status: experimental.** Readers accept only format version 1 and the layout
may change without migration. Rebuild indexes after upgrading.

An index is built once per capture and saved next to it
(`<trace>.utrace.utidx`). Afterwards, CLI questions are answered by reading
only the parts of the index they need, in milliseconds instead of re-parsing
the capture. Code: `src/utrace_index/` and the page bridge
`src/utrace_monotonic_timeline/persist.rs`.

## Commands

```text
uasset utrace index build <trace> [-o <index>] [--no-compress]
uasset utrace index info <target>
uasset utrace index frames <target> [--type game|rendering] [--longest <n>] [RANGE]
uasset utrace index intervals <target> RANGE [--thread <id>] [--search <text>] [--limit <n>] [--overview]
uasset utrace index timers <target> RANGE [--thread <id>] [--search <text>] [--group-by identity|timer]
uasset utrace index instances <target> SCOPE [RANGE] [--thread <id>] [--limit <n>]
uasset utrace index callers <target> SCOPE [RANGE] [--thread <id>] [--limit <n>]
uasset utrace index tree <target> RANGE [--thread <id>|--thread-name <name>]
uasset utrace index bookmarks|logs <target> [RANGE]
uasset utrace index verify <trace> [--scope <name>]...
```

`<target>` is a trace (its index is found next to it) or an index. RANGE is
`--frame <n>`, `--longest-frame`, `--start-cycle/--end-cycle` or
`--start-ms/--end-ms` (from the first CPU event). Every result is bounded,
says when it was truncated, and reports the range requests, bytes and phase
timings the query needed (`io` in JSON). Exit code 8 means the trace next to
the index is not the one it was built from.

## Layout

```text
header    16 B   "UTRCIDX\0", format version u32, flags u32 (bit 0: experimental)
pages     ...    CPU pages, raw or LZ4 block compressed (whichever is smaller)
sections  ...    see below
manifest  ...    source identity, timeline facts, section table, thread table
trailer   32 B   manifest offset u64, length u32, checksum u32, version u32,
                 reserved u32, "UTRCIDXE"
```

Opening reads the trailer and then the manifest: two requests, about 5 KB
on real captures, and no page or section bytes.

A **page** is one page of the in-memory monotonic timeline of one thread
(8192 enter/leave entries, or more when the open stack is deeper): the open
stack at the page start, the begin and metadata bitmaps, and the zig-zag
delta varint cycle and timer-id columns. Reading pages back yields the same
`Page` values the browser session keeps in memory, so disk range queries and
timer statistics run the in-memory code over only the loaded pages.

Sections (each with an FNV checksum, optionally LZ4):

| Section | Content |
| --- | --- |
| `Strings` | timer names and rendered metadata names |
| `SpecCatalog` | `(spec id, name)` sorted by id, 12 B each |
| `MetadataCatalog` | `(metadata id, spec id, rendered name)` sorted by id, 16 B each |
| `PageDirectory` | per page: begin/end cycle, offset, stored/raw length, entry, begin and stack counts, checksum; 48 B each, threads concatenated |
| `PostingsDirectory` | per resolved spec id: its page list location, page count, begin count |
| `PostingsData` | delta-varint page ordinals per spec; stored raw so one spec's list is one range read |
| `Frames` | every frame marker frame: number, type, begin, end |
| `Bookmarks` | every bookmark: cycle and rendered message |
| `LogPoints`, `LogMessages` | log point table; every message as `(cycle, log point)` (format string only, no arguments) |

A spec's postings list every page where a scope of that spec **begins or is
already open at the page start**. Every instance closes in such a page, and
every direct child of an instance closes in one, so "every instance of X"
and "callers and callees of X" read only those pages.

## Staleness

The manifest records the source length, its FNV-1a over every byte (the same
fingerprint the `timeline index` sidecar uses), and an FNV-1a over the length
and 17 evenly spaced 4 KiB windows. Queries compare the sampled hash with the
trace next to the index by default (about 68 KiB read), or every byte with
`--source-check full`. The sampled check misses an edit that changes no
sampled window and keeps the length; `full` catches any change.

## Safety

Every count read from the index is checked against format limits and the
bytes remaining before allocating. Pages, sections and the manifest are
checksummed. Truncated or damaged indexes produce errors, never panics; see
`src/utrace_index/tests.rs`.
