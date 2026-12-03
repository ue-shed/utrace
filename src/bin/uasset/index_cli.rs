//! `uasset utrace index ...`: build and query the trace index.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use utrace_parser::utrace::{CpuTimerStatsQuery, TimerGrouping};
use utrace_parser::utrace_digest::render_findings_text;
use utrace_parser::utrace_index::{
    AutoBuild, BuildOptions, BuildReason, ButterflyQuery, CallTreeNode, CallTreeQuery, Codec,
    CountingSource, CycleRange, DEFAULT_MAX_ANCESTORS, DEFAULT_ROW_LIMIT, FileSource, FrameRecord,
    FrameType, GpuQuery, IndexError, InstanceQuery, IntervalQuery, LocateOptions, Manifest,
    OverviewSource, ReadProfile, ReadStats, ScopeMatch, ScopeSelector, SectionKind, SourceCheck,
    SourceCheckMode, TraceIndex, VerifyOptions, WindowSelection, build_index, default_index_path,
    open_for_trace, verify_trace,
};

use super::{
    EXIT_IO, EXIT_MALFORMED, EXIT_RESOURCE_LIMIT, EXIT_USAGE, OutputFormat, parse_format,
    write_stdout,
};

/// An explicit index was built from a different trace than the one given.
const EXIT_STALE: u8 = 8;
const INDEX_SCHEMA_VERSION: u32 = 2;

pub(super) const HELP: &str = "\
Usage:
  uasset utrace index <command> <target> [options]

Commands:
  build <trace> [-o <index>]         Build (or rebuild) the index.
  info <target>                      Manifest: sources, sections, threads, levels.
  frames <target> [--type game|rendering] [--longest <n>] [RANGE]
  intervals <target> RANGE [--thread <id>] [--search <text>]   Earliest intervals.
  overview <target> [RANGE] [--thread <id>] [--limit <n>]      Longest visible intervals.
  timers <target> RANGE [--thread <id>] [--search <text>] [--group-by identity|timer]
  instances <target> SCOPE [RANGE] [--thread <id>] [--max-ancestors <n>]
  callers <target> SCOPE [RANGE] [--thread <id>]               Callers and callees.
  tree <target> RANGE [--thread <id>|--thread-name <name>] [--max-depth <n>] [--max-children <n>] [--max-nodes <n>]
  bookmarks <target> [RANGE]
  logs <target> [RANGE]
  gpu <target> [--gpu-start <ts> --gpu-end <ts>] [--queue <id>]
  gpu-frame <target> --gpu-frame <n>
  findings <target>                  What the digest found wrong, most severe first.
  digest | dashboard | inventory <target>    Embedded JSON, printed as stored.
  verify <trace> [--scope <name>]... [--max-frames <n>]

A trace target just works: the index next to it (<trace>.utidx) is used when
it is fresh, and built or rebuilt first otherwise (stale, damaged or another
format version), with a note on stderr saying why and how long it took. When
the trace's directory cannot be written the index goes to a per-user cache
directory: $UASSET_INDEX_DIR, or %LOCALAPPDATA%\\uasset\\utrace-index on Windows,
or $XDG_CACHE_HOME (~/.cache)/uasset/utrace-index elsewhere. An explicit
index (a .utidx target, or --index <path>) is never rebuilt: a stale or
unreadable explicit index is an error.

RANGE (half-open [start, end); every command uses the same overlap rule):
  --frame <n> [--frame-type game|rendering]   One frame by frame number.
  --longest-frame [--frame-type ...]          The longest frame.
  --start-cycle <n> --end-cycle <n>           Raw cycles.
  --window <start>:<end>                      Raw cycles, as printed by `utrace digest`.
  --start-ms <x> --end-ms <y>                 Milliseconds from the first CPU event.

SCOPE:
  --scope <name>           Exact timer name.
  --scope-contains <text>  Case-insensitive substring.
  --spec-id <id>           Timer spec id.

Options:
  --limit <n>                          Rows returned (default 20; results say when truncated).
  --index <path>                       Use this index for a trace target.
  --source-check sampled|full|none     Staleness check (default: sampled, about 68 KiB read).
  --codec deflate|lz4|none            Compression (default: deflate).
  --no-compress                       Alias for --codec none.
  --no-dashboard | --slim-dashboard   Omit the dashboard or its CPU summary rows.
  --window <start>:<end>               On build, keep detail in this cycle range (repeatable).
  --auto-windows                       On build, keep detail in the digest's selected windows.
  --no-scopes                          On build, omit scope instance and butterfly tables.
  --no-digest, --page-merge <n>, --row-cap <n>   Build options (default row cap: 0).
  --min-scope-us <x>                   On build or verify, lossy: drop CPU scopes that
                                       ended and lasted less than x us (decimals allowed).
                                       Scope tables keep each timer's elided count and time;
                                       per-page summaries let range timers add them back
                                       (marked approximate).
  --time-resolution-us <x>             On build or verify, lossy: store CPU timestamps
                                       rounded down to multiples of x us.
  --format text|json                   Output format (default: text).

Every query reports the range requests, bytes and time it needed. Exit code
8 means an explicit index does not match its trace.
";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Subcommand {
    Build,
    Info,
    Frames,
    Intervals,
    Overview,
    Timers,
    Instances,
    Callers,
    Tree,
    Bookmarks,
    Logs,
    Gpu,
    GpuFrame,
    Digest,
    Findings,
    Dashboard,
    Inventory,
    Verify,
}

impl Subcommand {
    const ALL: [Self; 18] = [
        Self::Build,
        Self::Info,
        Self::Frames,
        Self::Intervals,
        Self::Overview,
        Self::Timers,
        Self::Instances,
        Self::Callers,
        Self::Tree,
        Self::Bookmarks,
        Self::Logs,
        Self::Gpu,
        Self::GpuFrame,
        Self::Digest,
        Self::Findings,
        Self::Dashboard,
        Self::Inventory,
        Self::Verify,
    ];

    fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.name() == value)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Info => "info",
            Self::Frames => "frames",
            Self::Intervals => "intervals",
            Self::Overview => "overview",
            Self::Timers => "timers",
            Self::Instances => "instances",
            Self::Callers => "callers",
            Self::Tree => "tree",
            Self::Bookmarks => "bookmarks",
            Self::Logs => "logs",
            Self::Gpu => "gpu",
            Self::GpuFrame => "gpu-frame",
            Self::Digest => "digest",
            Self::Findings => "findings",
            Self::Dashboard => "dashboard",
            Self::Inventory => "inventory",
            Self::Verify => "verify",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum RangeArg {
    Frame(u64),
    LongestFrame,
    Cycles(u64, u64),
    Milliseconds(f64, f64),
}

impl Eq for RangeArg {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct IndexOptions {
    subcommand: Subcommand,
    target: PathBuf,
    format: OutputFormat,
    index: Option<PathBuf>,
    output: Option<PathBuf>,
    build: BuildOptions,
    source_check: Option<SourceCheckMode>,
    range: Option<RangeArg>,
    frame_type: FrameType,
    thread: Option<u16>,
    thread_name: Option<String>,
    search: Option<String>,
    limit: Option<usize>,
    group_by: TimerGrouping,
    scope: Option<ScopeSelector>,
    scopes: Vec<String>,
    longest: Option<usize>,
    max_ancestors: usize,
    max_depth: usize,
    max_children: usize,
    max_nodes: usize,
    max_frames: Option<usize>,
    gpu_range: Option<(u64, u64)>,
    queue: Option<u32>,
    gpu_frame: Option<u32>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum IndexCommand {
    Run(Box<IndexOptions>),
    Help,
}

fn value<'a>(arguments: &'a [OsString], index: &mut usize, flag: &str) -> Result<&'a str, String> {
    *index += 1;
    arguments
        .get(*index)
        .ok_or_else(|| format!("{flag} requires a value"))?
        .to_str()
        .ok_or_else(|| format!("{flag} value is not valid UTF-8"))
}

fn number<T: std::str::FromStr>(text: &str, flag: &str) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("{flag} requires a number, got {text:?}"))
}

/// A positive duration in microseconds, to the nearest nanosecond.
fn microseconds(text: &str, flag: &str) -> Result<NonZeroU64, String> {
    let value = number::<f64>(text, flag)?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!(
            "{flag} requires a positive number of microseconds, got {text:?}"
        ));
    }
    let nanoseconds = (value * 1_000.0).round();
    if !(1.0..=1e15).contains(&nanoseconds) {
        return Err(format!(
            "{flag} must be between 0.001 and 1e12 microseconds, got {text:?}"
        ));
    }
    NonZeroU64::new(nanoseconds as u64)
        .ok_or_else(|| format!("{flag} must be at least 0.001 microseconds"))
}

pub(super) fn parse(arguments: Vec<OsString>) -> Result<IndexCommand, String> {
    let Some(first) = arguments.first() else {
        return Err("utrace index requires a command; see `uasset utrace index --help`".into());
    };
    let first = first.to_str().unwrap_or_default();
    if matches!(first, "-h" | "--help" | "help") {
        return Ok(IndexCommand::Help);
    }
    let subcommand = Subcommand::parse(first)
        .ok_or_else(|| format!("unknown utrace index command {first:?}"))?;
    let mut options = IndexOptions {
        subcommand,
        target: PathBuf::new(),
        format: OutputFormat::Text,
        index: None,
        output: None,
        build: BuildOptions::default(),
        source_check: None,
        range: None,
        frame_type: FrameType::Game,
        thread: None,
        thread_name: None,
        search: None,
        limit: None,
        group_by: TimerGrouping::Identity,
        scope: None,
        scopes: Vec::new(),
        longest: None,
        max_ancestors: DEFAULT_MAX_ANCESTORS,
        max_depth: 8,
        max_children: 8,
        max_nodes: 120,
        max_frames: None,
        gpu_range: None,
        queue: None,
        gpu_frame: None,
    };
    let mut target = None;
    let mut build_windows = Vec::new();
    let mut auto_windows = false;
    let (mut start_cycle, mut end_cycle, mut start_ms, mut end_ms) = (None, None, None, None);
    let (mut gpu_start, mut gpu_end) = (None, None);
    let mut index = 1;
    while index < arguments.len() {
        let argument = arguments[index]
            .to_str()
            .ok_or_else(|| "argument is not valid UTF-8".to_owned())?;
        let (flag, inline) = match argument.split_once('=') {
            Some((flag, inline)) if flag.starts_with("--") => (flag, Some(inline.to_owned())),
            _ => (argument, None),
        };
        let take = |index: &mut usize| -> Result<String, String> {
            match &inline {
                Some(inline) => Ok(inline.clone()),
                None => value(&arguments, index, flag).map(str::to_owned),
            }
        };
        match flag {
            "-h" | "--help" => return Ok(IndexCommand::Help),
            "--format" => options.format = parse_format(take(&mut index)?.as_ref())?,
            "--index" => options.index = Some(PathBuf::from(take(&mut index)?)),
            "-o" | "--output" => options.output = Some(PathBuf::from(take(&mut index)?)),
            "--codec" => {
                options.build.codec = match take(&mut index)?.as_str() {
                    "deflate" => Codec::Deflate,
                    "lz4" => Codec::Lz4,
                    "none" => Codec::Raw,
                    value => {
                        return Err(format!(
                            "unknown index codec {value:?}; expected deflate, lz4 or none"
                        ));
                    }
                };
            }
            "--no-compress" => options.build.codec = Codec::Raw,
            "--no-dashboard" => options.build.embed_dashboard = false,
            "--slim-dashboard" => options.build.slim_dashboard = true,
            "--no-digest" => options.build.embed_digest = false,
            "--auto-windows" if subcommand == Subcommand::Build => auto_windows = true,
            "--no-scopes" if subcommand == Subcommand::Build => options.build.embed_scopes = false,
            "--page-merge" => {
                options.build.page_merge = number::<usize>(&take(&mut index)?, flag)?.clamp(1, 16);
            }
            "--row-cap" => options.build.scope_row_cap = number(&take(&mut index)?, flag)?,
            "--min-scope-us" if matches!(subcommand, Subcommand::Build | Subcommand::Verify) => {
                options.build.detail.min_scope_ns = Some(microseconds(&take(&mut index)?, flag)?);
            }
            "--time-resolution-us"
                if matches!(subcommand, Subcommand::Build | Subcommand::Verify) =>
            {
                options.build.detail.time_resolution_ns =
                    Some(microseconds(&take(&mut index)?, flag)?);
            }
            "--max-decoded-bytes" if subcommand == Subcommand::Build => {
                let limit = number::<u64>(&take(&mut index)?, flag)?;
                options.build.max_decoded_bytes = (limit > 0).then_some(limit);
            }
            "--source-check" => {
                options.source_check = Some(match take(&mut index)?.as_str() {
                    "sampled" => SourceCheckMode::Sampled,
                    "full" => SourceCheckMode::Full,
                    "none" => SourceCheckMode::Skipped,
                    other => return Err(format!("unknown --source-check mode {other:?}")),
                });
            }
            "--frame" => options.range = Some(RangeArg::Frame(number(&take(&mut index)?, flag)?)),
            "--longest-frame" => options.range = Some(RangeArg::LongestFrame),
            "--frame-type" | "--type" => {
                options.frame_type = match take(&mut index)?.as_str() {
                    "game" => FrameType::Game,
                    "rendering" => FrameType::Rendering,
                    other => return Err(format!("unknown frame type {other:?}")),
                };
            }
            "--start-cycle" => start_cycle = Some(number(&take(&mut index)?, flag)?),
            "--end-cycle" => end_cycle = Some(number(&take(&mut index)?, flag)?),
            "--window" => {
                // The digest's `window` and findings' `look` use this form.
                let window = take(&mut index)?;
                let (start, end) = window.split_once(':').ok_or_else(|| {
                    format!("--window expects <start>:<end> cycles, got {window:?}")
                })?;
                let (start, end) = (number(start, flag)?, number(end, flag)?);
                if subcommand == Subcommand::Build {
                    if start >= end {
                        return Err("--window start must precede its end".into());
                    }
                    build_windows.push(CycleRange::new(start, end));
                } else {
                    start_cycle = Some(start);
                    end_cycle = Some(end);
                }
            }
            "--start-ms" => start_ms = Some(number::<f64>(&take(&mut index)?, flag)?),
            "--end-ms" => end_ms = Some(number::<f64>(&take(&mut index)?, flag)?),
            "--gpu-start" => gpu_start = Some(number(&take(&mut index)?, flag)?),
            "--gpu-end" => gpu_end = Some(number(&take(&mut index)?, flag)?),
            "--queue" => options.queue = Some(number(&take(&mut index)?, flag)?),
            "--gpu-frame" => options.gpu_frame = Some(number(&take(&mut index)?, flag)?),
            "--thread" => options.thread = Some(number(&take(&mut index)?, flag)?),
            "--thread-name" => options.thread_name = Some(take(&mut index)?),
            "--search" => options.search = Some(take(&mut index)?),
            "--limit" => options.limit = Some(number(&take(&mut index)?, flag)?),
            "--group-by" => {
                options.group_by = match take(&mut index)?.as_str() {
                    "identity" => TimerGrouping::Identity,
                    "timer" => TimerGrouping::Timer,
                    other => return Err(format!("unknown --group-by {other:?}")),
                };
            }
            "--scope" => {
                let name = take(&mut index)?;
                options.scopes.push(name.clone());
                options.scope = Some(ScopeSelector::Name(name));
            }
            "--scope-contains" => options.scope = Some(ScopeSelector::Contains(take(&mut index)?)),
            "--spec-id" => {
                options.scope = Some(ScopeSelector::SpecId(number(&take(&mut index)?, flag)?));
            }
            "--longest" => options.longest = Some(number(&take(&mut index)?, flag)?),
            "--max-ancestors" => options.max_ancestors = number(&take(&mut index)?, flag)?,
            "--max-depth" => options.max_depth = number(&take(&mut index)?, flag)?,
            "--max-children" => options.max_children = number(&take(&mut index)?, flag)?,
            "--max-nodes" => options.max_nodes = number(&take(&mut index)?, flag)?,
            "--max-frames" => options.max_frames = Some(number(&take(&mut index)?, flag)?),
            other if other.starts_with('-') => {
                return Err(format!("unknown utrace index option {other:?}"));
            }
            _ if target.is_some() => {
                return Err("utrace index accepts exactly one target".into());
            }
            _ => target = Some(PathBuf::from(argument)),
        }
        index += 1;
    }
    options.target =
        target.ok_or_else(|| "utrace index requires a trace or index path".to_owned())?;
    if auto_windows {
        if !build_windows.is_empty() {
            return Err("--auto-windows and --window cannot be combined".into());
        }
        if !options.build.embed_digest {
            return Err("--auto-windows requires a digest; remove --no-digest".into());
        }
        options.build.windows = WindowSelection::AutoDigest;
    } else if !build_windows.is_empty() {
        options.build.windows = WindowSelection::Explicit(build_windows);
    }
    match (start_cycle, end_cycle, start_ms, end_ms) {
        (None, None, None, None) => {}
        (Some(start), Some(end), None, None) => options.range = Some(RangeArg::Cycles(start, end)),
        (None, None, Some(start), Some(end)) => {
            options.range = Some(RangeArg::Milliseconds(start, end));
        }
        _ => {
            return Err(
                "give both --start-cycle and --end-cycle, or both --start-ms and --end-ms".into(),
            );
        }
    }
    match (gpu_start, gpu_end) {
        (None, None) => {}
        (Some(start), Some(end)) => options.gpu_range = Some((start, end)),
        _ => return Err("give both --gpu-start and --gpu-end".into()),
    }
    if matches!(
        subcommand,
        Subcommand::Intervals | Subcommand::Timers | Subcommand::Tree
    ) && options.range.is_none()
    {
        return Err(format!(
            "utrace index {} requires a range (--frame, --longest-frame, cycles or ms)",
            subcommand.name()
        ));
    }
    if matches!(subcommand, Subcommand::Instances | Subcommand::Callers) && options.scope.is_none()
    {
        return Err(format!(
            "utrace index {} requires --scope, --scope-contains or --spec-id",
            subcommand.name()
        ));
    }
    if subcommand == Subcommand::GpuFrame && options.gpu_frame.is_none() {
        return Err("utrace index gpu-frame requires --gpu-frame <n>".into());
    }
    Ok(IndexCommand::Run(Box::new(options)))
}

pub(super) fn run(command: IndexCommand) -> u8 {
    match command {
        IndexCommand::Help => write_stdout(HELP.as_bytes()),
        IndexCommand::Run(options) => match execute(&options) {
            Ok(rendered) => write_stdout(rendered.as_bytes()),
            Err(failure) => {
                write_failure(options.format, options.subcommand, &failure);
                failure.exit_code()
            }
        },
    }
}

enum Failure {
    Index(IndexError),
    Usage(String),
}

impl Failure {
    fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Index(error) => match error {
                IndexError::Io(_) => EXIT_IO,
                IndexError::Stale(_) => EXIT_STALE,
                IndexError::ResourceLimit(_) => EXIT_RESOURCE_LIMIT,
                IndexError::InvalidQuery(_) | IndexError::NotFound(_) => EXIT_USAGE,
                _ => EXIT_MALFORMED,
            },
        }
    }
}

impl From<IndexError> for Failure {
    fn from(error: IndexError) -> Self {
        Self::Index(error)
    }
}

#[derive(Serialize)]
struct ErrorOutput<'a> {
    schema_version: u32,
    status: &'static str,
    command: &'static str,
    kind: &'a str,
    message: String,
}

fn write_failure(format: OutputFormat, subcommand: Subcommand, failure: &Failure) {
    let (kind, message) = match failure {
        Failure::Usage(message) => ("usage", message.clone()),
        Failure::Index(error) => (error.kind(), error.to_string()),
    };
    match format {
        OutputFormat::Text => eprintln!("uasset: utrace index {}: {message}", subcommand.name()),
        OutputFormat::Json => {
            let output = ErrorOutput {
                schema_version: INDEX_SCHEMA_VERSION,
                status: "error",
                command: subcommand.name(),
                kind,
                message,
            };
            match serde_json::to_string_pretty(&output) {
                Ok(json) => eprintln!("{json}"),
                Err(_) => eprintln!("uasset: utrace index failed: {kind}"),
            }
        }
    }
}

#[derive(Serialize)]
struct IoReport {
    open: ReadStats,
    query: ReadStats,
    /// Where query time went; the rest is walking and aggregation.
    query_profile: ReadProfile,
    open_ms: f64,
    query_ms: f64,
}

#[derive(Serialize)]
struct QueryOutput<'a, T: Serialize> {
    schema_version: u32,
    status: &'static str,
    command: &'static str,
    index: String,
    source_check: &'a SourceCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    built: Option<&'a AutoBuild>,
    io: IoReport,
    result: T,
}

/// An opened index and how it was obtained.
struct Opened {
    index: TraceIndex<CountingSource<FileSource>>,
    path: PathBuf,
    check: SourceCheck,
    built: Option<AutoBuild>,
    open: ReadStats,
    open_ms: f64,
}

fn reason_text(reason: &BuildReason) -> String {
    match reason {
        BuildReason::Missing => "no index yet".into(),
        BuildReason::Stale => "the index is stale".into(),
        BuildReason::OtherFormatVersion(version) => {
            format!("the index has format version {version}")
        }
        BuildReason::Unreadable(detail) => format!("the index is unreadable ({detail})"),
        _ => "rebuild requested".into(),
    }
}

fn open_target(options: &IndexOptions) -> Result<Opened, Failure> {
    let started = Instant::now();
    let target = &options.target;
    let explicit = target
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("utidx"));
    if explicit || options.index.is_some() {
        let (index_path, trace) = if explicit {
            let trace = target.with_extension("");
            (target.clone(), trace.is_file().then_some(trace))
        } else {
            (
                options.index.clone().expect("explicit index"),
                Some(target.clone()),
            )
        };
        let index = TraceIndex::open(CountingSource::new(FileSource::open(&index_path).map_err(
            |error| {
                IndexError::Io(std::io::Error::new(
                    error.kind(),
                    format!("cannot open index {}: {error}", index_path.display()),
                ))
            },
        )?))?;
        let open = index.source().stats();
        let mode = options.source_check.unwrap_or(SourceCheckMode::Sampled);
        let check = match trace {
            Some(trace) => index.check_source(&trace, mode)?,
            None if matches!(
                options.source_check,
                Some(SourceCheckMode::Sampled | SourceCheckMode::Full)
            ) =>
            {
                return Err(Failure::Usage(
                    "the index's trace is not next to it; pass the trace or --source-check none"
                        .into(),
                ));
            }
            None => index.check_source(Path::new(""), SourceCheckMode::Skipped)?,
        };
        return Ok(Opened {
            index,
            path: index_path,
            check,
            built: None,
            open,
            open_ms: started.elapsed().as_secs_f64() * 1_000.0,
        });
    }
    let opened = open_for_trace(
        target,
        &LocateOptions {
            source_check: options.source_check.unwrap_or(SourceCheckMode::Sampled),
            build: options.build.clone(),
            cache_dir: None,
        },
        |reason, path| {
            eprintln!(
                "uasset: building index for {} ({}); writing {}",
                target.display(),
                reason_text(reason),
                path.display()
            );
        },
    )?;
    if let Some(built) = &opened.built {
        eprintln!(
            "uasset: built {} in {:.1} s{}",
            built.index_path,
            built.elapsed_ms / 1_000.0,
            if built.used_cache_directory {
                " (the trace's directory is not writable; used the cache directory)"
            } else {
                ""
            }
        );
    }
    Ok(Opened {
        open: opened.index.source().stats(),
        index: opened.index,
        path: opened.path,
        check: opened.check,
        built: opened.built,
        open_ms: started.elapsed().as_secs_f64() * 1_000.0,
    })
}

fn execute(options: &IndexOptions) -> Result<String, Failure> {
    match options.subcommand {
        Subcommand::Build => return build(options),
        Subcommand::Verify => return verify(options),
        _ => {}
    }
    let opened = open_target(options)?;
    let index = &opened.index;
    let started = Instant::now();
    let render = |result: &dyn ErasedResult, text: &dyn Fn(&mut String)| {
        render(options, &opened, started, result, text)
    };
    match options.subcommand {
        Subcommand::Info => {
            let result = index.manifest();
            render(&result, &|out| text_info(out, result))
        }
        Subcommand::Frames => {
            let result = frames(index, options)?;
            render(&result, &|out| text_frames(out, &result))
        }
        Subcommand::Intervals | Subcommand::Overview => {
            let range = resolve_range(index, options)?;
            let query = IntervalQuery {
                range,
                thread_id: thread_id(index, options)?,
                search: options.search.clone(),
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
                approximate_count: false,
            };
            let (timeline, source) = if options.subcommand == Subcommand::Overview {
                let overview = index.overview(&query)?;
                (overview.timeline, Some(overview.source))
            } else {
                (index.intervals(&query)?, None)
            };
            #[derive(Serialize)]
            struct Output<'a> {
                #[serde(skip_serializing_if = "Option::is_none")]
                source: Option<OverviewSource>,
                #[serde(flatten)]
                timeline: &'a utrace_parser::utrace::CpuTimelineQueryResult,
            }
            let output = Output {
                source,
                timeline: &timeline,
            };
            render(&output, &|out| {
                let _ = writeln!(
                    out,
                    "{} intervals overlap cycles {}..{}{}{}",
                    timeline.interval_count,
                    timeline.begin_cycle,
                    timeline.end_cycle,
                    if timeline.truncated {
                        if options.subcommand == Subcommand::Overview {
                            "; longest listed"
                        } else {
                            "; earliest listed"
                        }
                    } else {
                        ""
                    },
                    match source {
                        Some(OverviewSource::Level {
                            level, rows_read, ..
                        }) => {
                            format!(" (overview level {level}, {rows_read} rows read)")
                        }
                        Some(_) => " (from pages)".into(),
                        None => String::new(),
                    }
                );
                for interval in &timeline.intervals {
                    let _ = writeln!(
                        out,
                        "  t{:<5} {:>14}..{:<14} {:>10} {}",
                        interval.thread_id,
                        interval.start_cycle,
                        interval.end_cycle,
                        ms_text(interval.duration_seconds.map(|s| s * 1_000.0)),
                        interval.rendered_name.as_deref().unwrap_or(&interval.name)
                    );
                }
            })
        }
        Subcommand::Timers => {
            let range = resolve_range(index, options)?.expect("range required");
            let result = index.timer_stats(&CpuTimerStatsQuery {
                group_by: options.group_by,
                start_cycle: Some(range.start_cycle),
                end_cycle: Some(range.end_cycle),
                thread_id: thread_id(index, options)?,
                search: options.search.clone(),
                limit: Some(options.limit.unwrap_or(DEFAULT_ROW_LIMIT)),
            })?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{} intervals, {} timers in cycles {}..{}{}{}",
                    result.interval_count,
                    result.distinct_timer_count,
                    result.begin_cycle,
                    result.end_cycle,
                    if result.truncated {
                        " (rows truncated)"
                    } else {
                        ""
                    },
                    if result.approximate {
                        " (approximate: includes summaries of elided short scopes)"
                    } else {
                        ""
                    }
                );
                let _ = writeln!(
                    out,
                    "  {:>10} {:>10} {:>9}  name",
                    "incl ms", "self ms", "count"
                );
                for row in &result.timers {
                    let _ = writeln!(
                        out,
                        "  {:>10} {:>10} {:>9}  {}",
                        ms_text(row.clipped_inclusive_seconds.map(|s| s * 1_000.0)),
                        ms_text(row.clipped_self_seconds.map(|s| s * 1_000.0)),
                        row.overlap_count,
                        row.rendered_name.as_deref().unwrap_or(&row.name)
                    );
                }
            })
        }
        Subcommand::Instances => {
            let result = index.instances(&InstanceQuery {
                scope: options.scope.clone().expect("scope required"),
                range: resolve_range(index, options)?,
                thread_id: thread_id(index, options)?,
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
                max_ancestors: options.max_ancestors,
            })?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{} instances of {} ({} ms total){}{}",
                    result.instance_count,
                    result.scope.names.join(", "),
                    ms_text(result.total_duration_ms),
                    if result.truncated {
                        format!(", longest {} listed", result.instances.len())
                    } else {
                        String::new()
                    },
                    elided_text(&result.scope, index.manifest().cycle_frequency)
                );
                for instance in &result.instances {
                    let _ = writeln!(
                        out,
                        "  {:>10} ms  t{:<5} cycle {:<14} depth {:<3}{}",
                        ms_text(instance.duration_ms),
                        instance.thread_id,
                        instance.begin_cycle,
                        instance.depth,
                        if instance.terminated {
                            ""
                        } else {
                            " (never ended)"
                        }
                    );
                    if !instance.ancestors.is_empty() {
                        let _ = writeln!(
                            out,
                            "      {}{} > {}",
                            if instance.ancestors_truncated {
                                "... > "
                            } else {
                                ""
                            },
                            instance.ancestors.join(" > "),
                            instance.name
                        );
                    }
                }
            })
        }
        Subcommand::Callers => {
            let result = index.butterfly(&ButterflyQuery {
                scope: options.scope.clone().expect("scope required"),
                range: resolve_range(index, options)?,
                thread_id: thread_id(index, options)?,
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
            })?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{}: {} instances, {} ms inclusive, {} ms self (cycles {}..{}){}",
                    result.scope.names.join(", "),
                    result.instance_count,
                    ms_text(result.inclusive_ms),
                    ms_text(result.self_ms),
                    result.range.start_cycle,
                    result.range.end_cycle,
                    elided_text(&result.scope, index.manifest().cycle_frequency)
                );
                for (label, total, truncated, rows) in [
                    (
                        "callers",
                        result.caller_count,
                        result.callers_truncated,
                        &result.callers,
                    ),
                    (
                        "callees",
                        result.callee_count,
                        result.callees_truncated,
                        &result.callees,
                    ),
                ] {
                    let _ = writeln!(
                        out,
                        "{label} ({total}{}):",
                        if truncated { ", truncated" } else { "" }
                    );
                    for row in rows {
                        let _ = writeln!(
                            out,
                            "  {:>10} ms {:>9}x  {}",
                            ms_text(row.inclusive_ms),
                            row.count,
                            row.name
                        );
                    }
                }
            })
        }
        Subcommand::Tree => {
            let range = resolve_range(index, options)?.expect("range required");
            let thread_id = match thread_id(index, options)? {
                Some(thread) => thread,
                None => game_thread(index)?,
            };
            let result = index.call_tree(&CallTreeQuery {
                range,
                thread_id,
                max_depth: options.max_depth,
                max_children: options.max_children,
                max_nodes: options.max_nodes,
            })?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "call tree of t{} {} over cycles {}..{}: {} ms, {} paths ({} listed){}",
                    result.thread_id,
                    result.thread_name,
                    result.range.start_cycle,
                    result.range.end_cycle,
                    ms_text(result.inclusive_ms),
                    result.node_count,
                    result.returned_nodes,
                    if result.truncated { ", truncated" } else { "" }
                );
                let _ = writeln!(out, "  {:>9} {:>9} {:>7}", "incl ms", "self ms", "count");
                text_tree(out, &result.roots, 0);
            })
        }
        Subcommand::Bookmarks => {
            let result =
                index.bookmarks(resolve_range(index, options)?, options.limit.unwrap_or(100))?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{} bookmarks{}",
                    result.bookmark_count,
                    if result.truncated { " (truncated)" } else { "" }
                );
                for row in &result.bookmarks {
                    let _ = writeln!(out, "  {:>14}  {}", row.cycle, row.message);
                }
            })
        }
        Subcommand::Logs => {
            let result =
                index.logs(resolve_range(index, options)?, options.limit.unwrap_or(100))?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{} log messages{}",
                    result.message_count,
                    if result.truncated { " (truncated)" } else { "" }
                );
                for row in &result.messages {
                    let _ = writeln!(
                        out,
                        "  {:>14}  {:?} {}: {}",
                        row.cycle, row.verbosity, row.category, row.message
                    );
                }
            })
        }
        Subcommand::Gpu => {
            let result = index.gpu_intervals(&GpuQuery {
                range: options
                    .gpu_range
                    .map(|(start, end)| CycleRange::new(start, end)),
                queue_id: options.queue,
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
            })?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "{} GPU intervals on {} queues{}",
                    result.interval_count,
                    result.queue_count,
                    if result.truncated {
                        "; earliest listed"
                    } else {
                        ""
                    }
                );
                for row in &result.intervals {
                    let _ = writeln!(
                        out,
                        "  q{:<3} {:>16}..{:<16} {:?} {}",
                        row.queue_id, row.start_timestamp, row.end_timestamp, row.kind, row.name
                    );
                }
            })
        }
        Subcommand::GpuFrame => {
            let frame = options.gpu_frame.expect("frame required");
            let result = index.gpu_frame(frame, options.limit.unwrap_or(DEFAULT_ROW_LIMIT))?;
            render(&result, &|out| {
                let _ = writeln!(
                    out,
                    "GPU frame {}: {} intervals, timestamps {}..{}{}",
                    result.frame_number,
                    result.interval_count,
                    result.begin_timestamp,
                    result.end_timestamp,
                    if result.truncated { "; truncated" } else { "" }
                );
                for row in &result.intervals {
                    let _ = writeln!(
                        out,
                        "  q{:<3} {:>16}..{:<16} {:?} {}",
                        row.queue_id, row.start_timestamp, row.end_timestamp, row.kind, row.name
                    );
                }
            })
        }
        Subcommand::Findings => {
            let json = index.json_section(SectionKind::Digest)?.ok_or_else(|| {
                Failure::Index(IndexError::NotFound(
                    "the index has no digest section (it was built with --no-digest)".into(),
                ))
            })?;
            let malformed = |error: serde_json::Error| {
                Failure::Index(IndexError::Malformed {
                    what: "embedded digest".into(),
                    detail: error.to_string(),
                })
            };
            match options.format {
                OutputFormat::Text => render_findings_text(json.as_bytes())
                    .map(|text| text.trim_start().to_owned())
                    .map_err(malformed),
                OutputFormat::Json => {
                    let mut digest =
                        serde_json::from_str::<serde_json::Value>(&json).map_err(malformed)?;
                    let findings = digest
                        .get_mut("findings")
                        .map(serde_json::Value::take)
                        .unwrap_or_default();
                    let mut out = serde_json::to_string(&findings).map_err(malformed)?;
                    out.push('\n');
                    Ok(out)
                }
            }
        }
        Subcommand::Digest | Subcommand::Dashboard | Subcommand::Inventory => {
            let kind = match options.subcommand {
                Subcommand::Digest => SectionKind::Digest,
                Subcommand::Dashboard => SectionKind::Dashboard,
                _ => SectionKind::Inventory,
            };
            let json = index.json_section(kind)?.ok_or_else(|| {
                Failure::Index(IndexError::NotFound(format!(
                    "the index has no {} section",
                    options.subcommand.name()
                )))
            })?;
            let mut json = json;
            json.push('\n');
            Ok(json)
        }
        Subcommand::Build | Subcommand::Verify => unreachable!("handled above"),
    }
}

/// Serialize helper so `render` can take any result by reference.
trait ErasedResult {
    fn json(&self) -> serde_json::Result<serde_json::Value>;
}

impl<T: Serialize> ErasedResult for T {
    fn json(&self) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(self)
    }
}

fn render(
    options: &IndexOptions,
    opened: &Opened,
    started: Instant,
    result: &dyn ErasedResult,
    text: &dyn Fn(&mut String),
) -> Result<String, Failure> {
    let query = opened.index.source().stats().since(opened.open);
    let query_ms = started.elapsed().as_secs_f64() * 1_000.0;
    match options.format {
        OutputFormat::Json => {
            let output = QueryOutput {
                schema_version: INDEX_SCHEMA_VERSION,
                status: "ok",
                command: options.subcommand.name(),
                index: opened.path.to_string_lossy().into_owned(),
                source_check: &opened.check,
                built: opened.built.as_ref(),
                io: IoReport {
                    open: opened.open,
                    query,
                    query_profile: opened.index.profile(),
                    open_ms: opened.open_ms,
                    query_ms,
                },
                result: result
                    .json()
                    .map_err(|error| Failure::Usage(format!("cannot serialize: {error}")))?,
            };
            let mut json = serde_json::to_string_pretty(&output)
                .map_err(|error| Failure::Usage(format!("failed to serialize output: {error}")))?;
            json.push('\n');
            Ok(json)
        }
        OutputFormat::Text => {
            let mut out = String::new();
            text(&mut out);
            let _ = writeln!(
                out,
                "[index {}: open {} req / {} B in {:.2} ms; query {} req in {} round trips / {} B in {:.2} ms; source check {:?}]",
                opened.path.display(),
                opened.open.requests,
                opened.open.bytes,
                opened.open_ms,
                query.requests,
                query.round_trips,
                query.bytes,
                query_ms,
                opened.check.mode
            );
            Ok(out)
        }
    }
}

fn thread_id<S: utrace_parser::utrace_index::RangeSource>(
    index: &TraceIndex<S>,
    options: &IndexOptions,
) -> Result<Option<u16>, Failure> {
    if let Some(thread) = options.thread {
        return Ok(Some(thread));
    }
    let Some(name) = &options.thread_name else {
        return Ok(None);
    };
    index
        .manifest()
        .threads
        .iter()
        .find(|thread| &thread.name == name)
        .map(|thread| Some(thread.thread_id))
        .ok_or_else(|| Failure::Usage(format!("no thread named {name:?} in this index")))
}

fn game_thread<S: utrace_parser::utrace_index::RangeSource>(
    index: &TraceIndex<S>,
) -> Result<u16, Failure> {
    let threads = &index.manifest().threads;
    threads
        .iter()
        .find(|thread| thread.name == "GameThread")
        .or_else(|| {
            threads
                .iter()
                .max_by_key(|thread| thread.completed_scope_count)
        })
        .map(|thread| thread.thread_id)
        .ok_or_else(|| Failure::Usage("the index has no CPU threads".into()))
}

fn resolve_range<S: utrace_parser::utrace_index::RangeSource>(
    index: &TraceIndex<S>,
    options: &IndexOptions,
) -> Result<Option<CycleRange>, Failure> {
    let manifest = index.manifest();
    let Some(range) = &options.range else {
        return Ok(None);
    };
    let range = match range {
        RangeArg::Cycles(start, end) => CycleRange::new(*start, *end),
        RangeArg::Milliseconds(start, end) => {
            let frequency = manifest.cycle_frequency.ok_or_else(|| {
                Failure::Usage("the trace has no cycle frequency; use cycles".into())
            })? as f64;
            let origin = manifest.begin_cycle.unwrap_or(0);
            let at = |ms: f64| origin.saturating_add((ms.max(0.0) * frequency / 1_000.0) as u64);
            CycleRange::new(at(*start), at(*end))
        }
        RangeArg::Frame(number) => {
            let frame = index
                .frames()?
                .iter()
                .find(|frame| {
                    frame.frame_type == options.frame_type && frame.frame_number == *number
                })
                .ok_or_else(|| {
                    Failure::Usage(format!("no {:?} frame {number}", options.frame_type))
                })?;
            CycleRange::new(frame.begin_cycle, frame.end_cycle)
        }
        RangeArg::LongestFrame => {
            let frame = longest_frames(index.frames()?, options.frame_type, 1)
                .into_iter()
                .next()
                .ok_or_else(|| Failure::Usage(format!("no {:?} frames", options.frame_type)))?;
            CycleRange::new(frame.begin_cycle, frame.end_cycle)
        }
    };
    Ok(Some(range))
}

fn longest_frames(frames: &[FrameRecord], frame_type: FrameType, count: usize) -> Vec<FrameRecord> {
    let mut frames = frames
        .iter()
        .filter(|frame| frame.frame_type == frame_type)
        .copied()
        .collect::<Vec<_>>();
    frames.sort_by(|left, right| {
        right
            .duration_cycles
            .cmp(&left.duration_cycles)
            .then_with(|| left.frame_number.cmp(&right.frame_number))
    });
    frames.truncate(count);
    frames
}

#[derive(Serialize)]
struct FramesResult {
    frame_type: FrameType,
    frame_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    range: Option<CycleRange>,
    matched: u64,
    truncated: bool,
    order: &'static str,
    frames: Vec<FrameRecord>,
}

fn frames<S: utrace_parser::utrace_index::RangeSource>(
    index: &TraceIndex<S>,
    options: &IndexOptions,
) -> Result<FramesResult, Failure> {
    let all = index.frames()?;
    let frame_type = options.frame_type;
    let frame_count = all
        .iter()
        .filter(|frame| frame.frame_type == frame_type)
        .count() as u64;
    let range = resolve_range(index, options)?;
    let limit = options.limit.unwrap_or(DEFAULT_ROW_LIMIT).max(1);
    if let Some(count) = options.longest {
        let frames = longest_frames(all, frame_type, count.max(1));
        return Ok(FramesResult {
            frame_type,
            frame_count,
            range: None,
            matched: frame_count,
            truncated: (frames.len() as u64) < frame_count,
            order: "longest_first",
            frames,
        });
    }
    let matching = all
        .iter()
        .filter(|frame| frame.frame_type == frame_type)
        .filter(|frame| {
            range.is_none_or(|range| range.overlaps(frame.begin_cycle, frame.end_cycle))
        })
        .copied()
        .collect::<Vec<_>>();
    Ok(FramesResult {
        frame_type,
        frame_count,
        range,
        matched: matching.len() as u64,
        truncated: matching.len() > limit,
        order: "time",
        frames: matching.into_iter().take(limit).collect(),
    })
}

fn text_frames(out: &mut String, result: &FramesResult) {
    let _ = writeln!(
        out,
        "{} of {} {:?} frames ({}){}",
        result.frames.len(),
        result.frame_count,
        result.frame_type,
        result.order,
        if result.truncated { ", truncated" } else { "" }
    );
    for frame in &result.frames {
        let _ = writeln!(
            out,
            "  frame {:<8} {:>14}..{:<14} {:>9} ms  gpu work {} ({} cycles)",
            frame.frame_number,
            frame.begin_cycle,
            frame.end_cycle,
            ms_text(frame.duration_ms),
            frame.gpu_submitted_work_count,
            frame.gpu_submitted_work_cycles
        );
    }
}

fn text_info(out: &mut String, manifest: &Manifest) {
    let _ = writeln!(
        out,
        "UTrace index format {} (pages v{}, {} in-memory pages per stored page), built by {}",
        manifest.format_version, manifest.page_version, manifest.page_merge, manifest.builder
    );
    let _ = writeln!(
        out,
        "source {} ({} bytes, fingerprint {:016x})",
        manifest.source.name, manifest.source.bytes, manifest.source.fingerprint
    );
    let _ = writeln!(
        out,
        "{} CPU scopes begun, {} ended (dashboard intervals {}); {} pages, {} entries, {} threads",
        manifest.begin_count,
        manifest.completed_scope_count,
        manifest.dashboard_interval_count,
        manifest.page_count,
        manifest.entry_count,
        manifest.threads.len()
    );
    if manifest.cycle_quantum.is_some() || manifest.scope_elision.is_some() {
        let _ = writeln!(out, "lossy detail: {}", detail_text(manifest));
    } else {
        let _ = writeln!(
            out,
            "detail: exact (no scopes elided, full timestamp resolution)"
        );
    }
    if !manifest.kept_windows.is_empty() {
        let _ = writeln!(out, "kept_windows (cycles):");
        for window in &manifest.kept_windows {
            let _ = writeln!(out, "  [{}..{})", window.start_cycle, window.end_cycle);
        }
    }
    let _ = writeln!(out, "sections:");
    for section in &manifest.sections {
        let _ = writeln!(
            out,
            "  {:<20} {:>12} B stored {:>12} B raw {:>10} items {:?}",
            format!("{:?}", section.kind),
            section.stored_len,
            section.raw_len,
            section.item_count,
            section.codec
        );
    }
    let _ = writeln!(out, "overview levels:");
    for (level, entry) in manifest.levels.iter().enumerate() {
        let _ = writeln!(
            out,
            "  {level}: {} intervals at least {} cycles long",
            entry.row_count, entry.threshold_cycles
        );
    }
    let mut threads = manifest.threads.iter().collect::<Vec<_>>();
    threads.sort_by_key(|thread| std::cmp::Reverse(thread.completed_scope_count));
    let _ = writeln!(out, "busiest threads:");
    for thread in threads.iter().take(10) {
        let _ = writeln!(
            out,
            "  t{:<5} {:<28} {:>10} scopes {:>6} pages",
            thread.thread_id, thread.name, thread.completed_scope_count, thread.page_count
        );
    }
}

/// "scopes under 5 us elided (8 scopes); timestamps at 1 us" style summary.
fn detail_text(manifest: &Manifest) -> String {
    let duration = |cycles: u64| {
        manifest.cycle_frequency.map_or_else(
            || format!("{cycles} cycles"),
            |frequency| format!("{} us", cycles as f64 * 1e6 / frequency as f64),
        )
    };
    let mut parts = Vec::new();
    if let Some(elision) = manifest.scope_elision {
        parts.push(format!(
            "scopes under {} elided ({} scopes)",
            duration(elision.min_cycles.get()),
            elision.elided_scope_count
        ));
    }
    if let Some(quantum) = manifest.cycle_quantum {
        parts.push(format!(
            "timestamps at {} ({} cycles)",
            duration(quantum.get()),
            quantum
        ));
    }
    parts.join("; ")
}

/// " (+N elided, X ms)" when a lossy build dropped instances of the scope.
fn elided_text(scope: &ScopeMatch, frequency: Option<u64>) -> String {
    if scope.elided_instance_count == 0 {
        return String::new();
    }
    format!(
        "; {}{} more under the minimum elided ({} ms)",
        if scope.elided_approximate {
            "about "
        } else {
            ""
        },
        scope.elided_instance_count,
        ms_text(
            frequency.map(|frequency| {
                scope.elided_duration_cycles as f64 * 1_000.0 / frequency as f64
            })
        )
    )
}

fn text_tree(out: &mut String, nodes: &[CallTreeNode], depth: usize) {
    for node in nodes {
        let _ = writeln!(
            out,
            "  {:>9} {:>9} {:>7}  {}{}",
            ms_text(node.inclusive_ms),
            ms_text(node.self_ms),
            node.count,
            "  ".repeat(depth),
            node.name
        );
        text_tree(out, &node.children, depth + 1);
        if node.omitted_children > 0 {
            let _ = writeln!(
                out,
                "  {:>9} {:>9} {:>7}  {}... {} more",
                "",
                "",
                "",
                "  ".repeat(depth + 1),
                node.omitted_children
            );
        }
    }
}

fn ms_text(ms: Option<f64>) -> String {
    ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.3}"))
}

fn build(options: &IndexOptions) -> Result<String, Failure> {
    let output = options
        .output
        .clone()
        .unwrap_or_else(|| default_index_path(&options.target));
    let started = Instant::now();
    let report = build_index(&options.target, &output, options.build.clone())?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    match options.format {
        OutputFormat::Json => {
            #[derive(Serialize)]
            struct BuildOutput<'a> {
                schema_version: u32,
                status: &'static str,
                command: &'static str,
                elapsed_ms: f64,
                result: &'a utrace_parser::utrace_index::BuildReport,
            }
            let mut json = serde_json::to_string_pretty(&BuildOutput {
                schema_version: INDEX_SCHEMA_VERSION,
                status: "ok",
                command: "build",
                elapsed_ms,
                result: &report,
            })
            .map_err(|error| Failure::Usage(error.to_string()))?;
            json.push('\n');
            Ok(json)
        }
        OutputFormat::Text => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "built {} ({} bytes from a {}-byte trace) in {:.0} ms: decode {:.0}, finish {:.0}, analyze {:.0}, write {:.0} ms",
                report.index_path,
                report.index_bytes,
                report.source_bytes,
                elapsed_ms,
                report.decode_ms,
                report.finish_ms,
                report.analyze_ms,
                report.write_ms
            );
            let _ = writeln!(
                out,
                "{} scopes ({} ended; dashboard {}), {} threads, {} pages, {} scopes ({} with instance rows, {} rows), {} frames, {} bookmarks, {} log messages, {} GPU intervals",
                report.begin_count,
                report.completed_scope_count,
                report.dashboard_interval_count,
                report.thread_count,
                report.page_count,
                report.scope_count,
                report.scopes_with_rows,
                report.instance_rows,
                report.frame_count,
                report.bookmark_count,
                report.log_message_count,
                report.gpu_interval_count
            );
            if let Some(error) = &report.digest_error {
                let _ = writeln!(out, "no digest embedded: {error}");
            }
            if let Some(elided) = report.elided_scope_count {
                let _ = writeln!(
                    out,
                    "{elided} short scopes elided (counted in scope tables, not stored)"
                );
            }
            for size in &report.sizes {
                let _ = writeln!(
                    out,
                    "  {:<24} {:>12} B stored {:>12} B raw {:>10} items",
                    size.name, size.stored_bytes, size.raw_bytes, size.items
                );
            }
            Ok(out)
        }
    }
}

fn verify(options: &IndexOptions) -> Result<String, Failure> {
    let report = verify_trace(
        &options.target,
        &VerifyOptions {
            scopes: options.scopes.clone(),
            max_frames: options.max_frames,
            build: Some(options.build.clone()),
        },
    )?;
    let rendered = match options.format {
        OutputFormat::Json => {
            let mut json = serde_json::to_string_pretty(&report)
                .map_err(|error| Failure::Usage(error.to_string()))?;
            json.push('\n');
            json
        }
        OutputFormat::Text => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "verify {}: {} in {:.0} ms",
                options.target.display(),
                if report.passed { "PASSED" } else { "FAILED" },
                report.elapsed_ms
            );
            for check in &report.checks {
                let _ = writeln!(
                    out,
                    "  [{}] {} ({} compared, {} mismatches) {}",
                    if check.mismatches == 0 { "ok" } else { "FAIL" },
                    check.name,
                    check.compared,
                    check.mismatches,
                    check.detail
                );
            }
            out
        }
    };
    if report.passed {
        Ok(rendered)
    } else {
        let _ = write_stdout(rendered.as_bytes());
        Err(Failure::Index(IndexError::InvalidQuery(
            "index answers differ from the in-memory paths".into(),
        )))
    }
}
