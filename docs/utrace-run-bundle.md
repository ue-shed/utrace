# UTrace run bundles

A run bundle is what a daily benchmark uploads instead of the full capture: a
digest of the whole run plus a slice that keeps a few windows at full detail,
tied together by a manifest. On a 120 MB capture the bundle is about 21 MB
(6 MB gzipped), almost all of it the slice.

```text
uasset utrace bundle <trace|-> --output <dir> [range and table options] [--packet-compression none|lz4] [--format text|json]
```

The command reads the source once, runs `utrace digest` (see
[`utrace-digest.md`](utrace-digest.md)) with the same range and table flags
(`--start-cycle`/`--from-bookmark`, `--end-cycle`/`--to-bookmark`, `--top`,
`--tree-min-share`, `--max-regimes`), slices the windows the digest selected
(see `src/utrace_slice.rs`), and writes three plain files:

| File | Contents |
| --- | --- |
| `bundle.json` | the manifest below (pretty-printed) |
| `digest.json` | byte-identical to `uasset utrace digest --format json` |
| `slice.utrace` | a valid `.utrace` with full detail inside the windows |
| `index.utidx` | only with `--index`: the whole-capture index ([`utrace-index.md`](utrace-index.md)) |

The manifest is written last, so a directory with `bundle.json` is complete.
Gzip the files for upload if you like; the web view detects gzip by its magic
bytes and also tries `<name>.gz` when `<name>` is missing. Exit codes follow
the other commands: 64 for usage and unmatched or empty ranges, 4 for I/O, 3
when the range holds no complete Game frame and so no window (`no_windows`).
The library entry points are `utrace_bundle::build_bundle` and
`utrace_bundle::write_bundle`.

## Manifest (schema `utrace-run-bundle`, version 1)

```text
schema, schema_version
tool             name, version                      (crate that wrote it)
source           file_name, bytes, fingerprint      (fnv1a64 of the whole source)
cycle_frequency
range            the digest's analysis range: start_cycle, end_cycle, duration_ms,
                 start{source,...}, end{source,...}
windows[]        the digest's windows: start_cycle, end_cycle, window, duration_ms,
                 frames[], includes_following_frame, reasons[{kind, ...}]
files.digest     path, bytes, fingerprint, schema, schema_version
files.slice      path, bytes, fingerprint, packet_compression
files.index      optional: path, bytes, format_version   (written by --index)
slice            kept_windows[{start_cycle, end_cycle}]  (merged by the slicer)
                 kept_ms, events_kept, events_dropped,
                 cpu{scopes_kept, scopes_dropped, open_scopes_*, records_*, metadata_*, ...},
                 transport_events_dropped, unwrapped_scope_events_kept,
                 gpu_zero_timestamps_dropped, fallback_event_types[], not_preserved[]
```

- `files.*.path` is relative to the manifest. Readers resolve it against the
  manifest's location, never against the page.
- `bytes` and `fingerprint` describe the plain file. Fingerprints are
  `fnv1a64:<16 hex digits>`, the same FNV-1a 64 the digest uses for the
  source (`SourceFingerprint` in `src/utrace_timeline.rs`).
- `files.index` names a `.utidx` index of the whole source. It has no
  fingerprint of its own, because checking one would mean downloading the
  index; a reader checks `bytes` and that the index manifest's source
  fingerprint equals `source.fingerprint`. `uasset utrace bundle --index`
  builds it (a second pass over the capture, so it needs a file, not stdin)
  before writing the manifest.
- `windows` repeat the digest so a reader can describe the slice before the
  digest arrives. `slice.kept_windows` are the slicer's merged windows:
  touching windows become one.
- `not_preserved` is the slicer's plain-language list of what the slice does
  not reproduce. It always includes that provider totals describe only the
  kept windows.
- Version 1 readers must reject other versions. Any rename, removal or change
  of meaning bumps `schema_version`; new optional fields do not.

## Web run view

`/utrace/run` opens a bundle, or a capture index on its own:

- by URL: `/utrace/run?bundle=<url of bundle.json>`. Relative URLs resolve
  against the page. The other files are fetched next to the manifest; a
  cross-origin host must send `Access-Control-Allow-Origin`.
- from local files: choose or drop `bundle.json`, `digest.json` and
  `slice.utrace` (any of them `.gz`), or their folder.
- an index: `/utrace/run?index=<url of .utidx>`, or choose a local `.utidx`.
  See [Reading an index in the browser](utrace-index.md#reading-an-index-in-the-browser).

When the bundle names an index (`files.index`), the view opens the index
after the digest, checks its size and source fingerprint against the
manifest, and drills in through it: every frame and range of the run opens at
full detail, and the slice is not downloaded. If the index is missing, does
not match, or its server does not answer range requests, the view says why
and falls back to the slice.

### Findings

The digest's findings come first after the frame-time chart, most severe
first. Each card shows the severity, kind and score, the statement (regimes
and frames counted from 1, as the chart labels them; the digest counts from
0), the facts specific to its kind (the attributed scopes of a regime shift,
the waiting scopes, worker cores per regime, ...), and where to look: thread,
scopes and window. Hovering a card marks its window on the chart. **Look at
the scope** opens the window in the timing workspace with the first scope
selected and the Scope panel showing its instances; regime findings also
offer the regimes' typical frames, and outlier findings each worst frame.
"Why this is a finding" lists the thresholds passed and what would disprove
it. Without an index, a look target outside the slice's kept windows is
disabled and says so.

The overview renders from the manifest and digest alone: the frame-time series
with regimes and windows marked, summary statistics, the regime table,
per-thread timer tables (whole range or one regime, per frame or total, with
the remainder row and evidence grade), the game, render and RHI call trees,
worker utilisation, bookmarks and log points, and capture, build and slice
details. The slice downloads in the background and is checked against the
manifest's size and fingerprint before use.

Opening a window loads the slice into the timing workspace through the normal
WASM session, preset to that window. In slice mode the workspace:

- lists the windows with their reasons and steps between them;
- draws the frame navigator as one segment per window with hatched "not kept"
  breaks, so discarded time never reads as idle time or missing frames;
- hides frames that only touch a window edge, whose work was only partly kept;
- limits every range (chart drag, exact cycles, timeline zoom, jumps from
  other panels) to one window and says so when it trims a request;
- labels panel totals as covering the kept windows only.

Range timer rows now report clipped self time (inclusive time minus the
clipped time of direct children on the same thread) next to clipped inclusive
time, so a window's timers can be ranked the way the digest ranks scopes.

Errors are specific: unreachable host or CORS, HTTP status, a missing file
(naming the paths tried), an unknown schema or version, malformed JSON, failed
decompression, and files whose size or fingerprint do not match the manifest.
A slice problem leaves the digest overview usable.

`src/lib/run-bundle/digest.ts` is a standalone typed model of the digest,
meant as the base for comparing a run with a baseline.
