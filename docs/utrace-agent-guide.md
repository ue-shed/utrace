# Investigating a capture

How to go from a `.utrace` file to "this is what is slow, and here is the
evidence" with the `uasset` CLI. Written for an agent or a person at a shell.
Format details live in [`utrace-digest.md`](utrace-digest.md) and
[`utrace-index.md`](utrace-index.md).

There is no setup step. Every `utrace index` command takes the trace path and
builds `<trace>.utidx` next to it the first time (about 6 s per 100 MB of
trace); later queries take tens of milliseconds. Add `--format json` to any
command for machine-readable output.

## 1. Ask what is wrong

```
uasset utrace index findings Run.utrace
```

Each finding is one statement and one `look:` line:

```
[high] Multicast_BroadcastEnemyKilledEvent nests inside itself 175 deep on GameThread in regime #4; the outermost call lasts 1912.6 ms
    look: GameThread; regime #4; --window 14149710423333:14149729548837; scopes: Multicast_BroadcastEnemyKilledEvent
```

The `look:` line gives the thread, a cycle window and the scope names to use in
the queries below. Findings are ranked, most severe first. The JSON form also
carries the thresholds each finding crossed and what would falsify it.

Findings cover the whole run from the first to the last game frame, startup
included. For one phase of a benchmark, compute a digest for that phase:

```
uasset utrace digest Run.utrace --from-bookmark "Measuring" --to-bookmark "Done"
uasset utrace index bookmarks Run.utrace --limit 500     # to find bookmark text
```

## 2. Check a finding against the capture

Use the window and scope from the `look:` line.

| Question | Command |
| --- | --- |
| What ran in this window, by time? | `uasset utrace index timers Run.utrace --window A:B --thread-name GameThread` |
| What does the call tree look like? | `uasset utrace index tree Run.utrace --window A:B --thread-name GameThread --max-depth 8` |
| Where is this scope called from, and how long is each call? | `uasset utrace index instances Run.utrace --scope "Name" --limit 10` |
| Who calls it and what does it call? | `uasset utrace index callers Run.utrace --scope "Name"` |
| Which frames are the worst? | `uasset utrace index frames Run.utrace --longest 10` |
| What happened in the worst frame? | `uasset utrace index tree Run.utrace --longest-frame --thread-name GameThread` |
| What was logged around then? | `uasset utrace index logs Run.utrace --window A:B` |
| What was the GPU doing? | `uasset utrace index gpu-frame Run.utrace --gpu-frame N` |

`timers` and `instances` accept `--thread <id>`; `uasset utrace index info`
lists thread ids and names. `--scope` is an exact name; `--scope-contains`
matches a substring.

## 3. Compare two runs

```
uasset utrace digest Baseline.utrace  --rows complete --format json > base.json
uasset utrace digest Candidate.utrace --rows complete --format json > cand.json
uasset utrace diff base.json cand.json
```

Use the same range flags on both sides. The diff reports the frame-time change
and the scopes that account for it on the thread that bounds the frame. Scopes
are matched by scope name and thread name.

## Things that trip people up

- **Frame numbers differ between tools.** `index frames` and `--frame <n>` use
  the trace's own frame number. A digest's "frame 1" is the second game frame
  of its analysis range. Go between them with a cycle window, never a number.
- **Inclusive time of a recursive scope** is summed over every nested call in
  `index timers`, so it can exceed the window. The digest counts only the
  outermost call. Compare self time, or read the call tree.
- **Absent is not zero.** A default digest lists the top rows per table and a
  remainder. Use `--rows complete` before concluding a scope is gone.
- **Results are bounded** (`--limit`, default 20) and say when they are
  truncated.
- **Waiting is not work.** A thread that is mostly waiting is rarely the
  bottleneck; the findings name the thread that is saturated.
- **A capture with the CSV profiler running** carries its overhead in every
  scope. Benchmark traces should be taken without it.
- **An index is tied to its trace.** If the trace changes, the next query
  rebuilds the index. An index passed explicitly (`--index`, or a `.utidx`
  path) is never rebuilt and exits with code 8 when stale.

## Sharing a run

`uasset utrace bundle Run.utrace -o out/` writes a small digest and a sliced
trace covering the chosen windows, for upload and for the web run view
(`/utrace/run?bundle=<url>`); see [`utrace-run-bundle.md`](utrace-run-bundle.md).
