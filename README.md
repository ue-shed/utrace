# UTrace parser

Read-only parsing and bounded analysis for Unreal Engine `.utrace` captures.

This repository owns the UTrace transport decoder, event registry, provider
aggregation, dashboards, progressive sessions, timeline indexes, and the
browser WebAssembly binding. Common bounded byte-reading and archive error
behavior comes from the pinned UE Shed dependency in
[`ue-shed`](https://github.com/ue-shed/ue-shed).

## Install

The command-line tool is `uasset`.

- **Prebuilt:** download the archive for your platform from
  [Releases](https://github.com/ue-shed/utrace/releases) (Windows x64, Linux
  x64 and arm64, macOS arm64 and x64) and check it against `SHA256SUMS`. The
  Linux builds need glibc 2.34 or later; on older or musl-based systems,
  install from source.
- **From source** (Rust 1.88 or later):

  ```text
  cargo install --locked --git https://github.com/ue-shed/utrace --tag v0.6.0 --bin uasset --features utrace-parallel,utrace-symbols utrace-parser
  ```

  The package name at the end is needed because the repository also holds a
  fuzzing package.

To use the library from Rust, depend on a tag. The crate is not on crates.io
because it depends on `uasset-parser` from git:

```toml
utrace-parser = { git = "https://github.com/ue-shed/utrace", tag = "v0.6.0" }
```

From JavaScript, use the npm package
[`@ue-shed/utrace-parser-wasm`](#browser-webassembly-package).

A version tag (`v*`) runs `.github/workflows/release.yml`, which builds the
binaries and attaches them to a draft release for a person to publish.

## Rust crate

The library exposes the UTrace API from `src/utrace.rs` and its focused helper
modules. The native command-line target retains a legacy name for
compatibility; its UTrace commands are:

```text
cargo run -- utrace inspect Trace.utrace --format json
cargo run -- utrace inventory Trace.utrace --format json
cargo run -- utrace dashboard Trace.utrace --format json
cargo run -- utrace timeline index Trace.utrace --output Trace.utix --format json
cargo run -- utrace timeline query Trace.utix --format json
cargo run -- utrace coverage Trace.utrace --format json
cargo run -- utrace html Trace.utrace --output Trace.html
cargo run -- utrace slice Trace.utrace --output Slice.utrace --window <start_cycle>:<end_cycle> [--window ...] --format json
cargo run -- utrace digest Trace.utrace --format json [--from-bookmark <text>] [--to-bookmark <text>] [--rows top|complete]
cargo run -- utrace diff Baseline.digest.json Candidate.digest.json [--format json]
cargo run -- utrace bundle Trace.utrace --output RunBundle [--from-bookmark <text>] [--to-bookmark <text>]
```

`utrace bundle` is the one command a benchmark run needs: it digests the
capture, slices the windows the digest selected, and writes `bundle.json`,
`digest.json` and `slice.utrace` into one directory. The web app opens the
bundle at `/utrace/run?bundle=<url of bundle.json>` or from local files. See
[`docs/utrace-run-bundle.md`](docs/utrace-run-bundle.md).

`utrace digest` also lists findings (candidate problems with the numbers,
thresholds and falsifiers behind them), and `utrace diff` compares two digests
of the same benchmark; see [`docs/utrace-digest.md`](docs/utrace-digest.md).

`utrace index <query> <trace>` answers questions about one capture (frames,
timers, call trees, every instance of a scope, callers, logs, GPU) from an
on-disk index it builds on first use; see
[`docs/utrace-index.md`](docs/utrace-index.md). To investigate a capture from
scratch, start with [`docs/utrace-agent-guide.md`](docs/utrace-agent-guide.md).

`utrace slice` writes a much smaller `.utrace` that keeps full detail only for
the given half-open cycle windows. CPU scopes, GPU breadcrumbs and work,
regions, frames and scope-timed events are kept whole when their interval
overlaps a window, timed points when their timestamp is inside one, and
definitions always; the slice opens with every command above and in the
browser. The JSON report lists what was kept, dropped, or not preserved.
`--packet-compression lz4` writes LZ4 packets; the default plain packets
compress better with gzip or zstd. The exhaustive real-capture check is
`tests/utrace_slice_equivalence.rs` (set `UTRACE_SLICE_CAPTURE`, run with
`--ignored`).

Run the native checks with:

```text
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
```

Real-capture tests are feature-gated and accept `UTRACE_FIXTURE`,
`UTRACE_FIXTURE_DIR`, and the provider-specific fixture variables documented
in `tests/utrace_fixture.rs`.

## Browser WebAssembly package

[`@ue-shed/utrace-parser-wasm`](packages/utrace-parser-wasm) supports portable
browser WASM and an explicit `/node` entry suitable for subprocess use. Large
browser captures should be parsed in a web worker. It exposes
`inspect`, `inventory`, `dashboard`, `dashboardBundle`, and
`createProgressiveDashboard`.

`DashboardOptions` bounds output selection; it does not enable parallelism.
The npm artifact is serial portable WASM. The repository web viewer can also
build a threaded shared-memory variant, which requires cross-origin isolation.
See the package README for the Node CLI, runtime tradeoffs, and optional
Node/Bun real-trace benchmark.

```text
cd packages/utrace-parser-wasm
npm install
npm run build
npm run check
npm publish
```

The package build requires `wasm-pack` and the
`wasm32-unknown-unknown` Rust target. `npm publish` runs the repository Rust
checks, builds the WASM artifact, and validates the package contents.

The local SolidJS web UI is in [`web/`](web/). It is documented and supported
as a UTrace viewer:

```text
cd web
npm install
npm run dev
```

The web viewer also has a real-capture Playwright benchmark and an optional
Unreal Insights comparison runner. Every repetition uses a fresh browser process
and measures launch-to-app, launch-to-dashboard, and launch-to-timeline paint in
addition to the detailed parser and renderer spans:

```text
cd web
node scripts/benchmark-utrace-e2e.mjs --input C:\traces\capture.utrace --repeat 3
```

The measurement contract, artifacts, caveats, and current baseline are in
[`docs/utrace-e2e-performance.md`](docs/utrace-e2e-performance.md).

## Shared byte-reader dependency

`Cargo.toml` pins the shared UE Shed reader dependency to an exact Git
revision. UTrace uses only its bounded reader and archive error types. If that
reader seam becomes unstable, extracting a small shared Rust crate is the next
step.
