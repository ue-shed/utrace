//! `uasset utrace index ...`: build and query the experimental trace index.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use utrace_parser::utrace::{CpuTimelineQuery, CpuTimerStatsQuery, TimerGrouping};
use utrace_parser::utrace_index::{
    BuildOptions, ButterflyQuery, CallTreeNode, CallTreeQuery, CountingSource, CycleRange,
    DEFAULT_MAX_ANCESTORS, DEFAULT_ROW_LIMIT, FileSource, FrameRecord, FrameType, IndexError,
    InstanceQuery, ReadProfile, ReadStats, ScopeSelector, SourceCheck, SourceCheckMode, TraceIndex,
    VerifyOptions, build_index, default_index_path, verify_trace,
};

use super::{
    EXIT_IO, EXIT_MALFORMED, EXIT_RESOURCE_LIMIT, EXIT_USAGE, OutputFormat, parse_format,
    write_stdout,
};

/// The index was built from a different trace than the one next to it.
const EXIT_STALE: u8 = 8;
const INDEX_SCHEMA_VERSION: u32 = 1;

pub(super) const HELP: &str = "\
Usage:
  uasset utrace index build <trace> [-o <index>] [--no-compress]
  uasset utrace index info <target>
  uasset utrace index frames <target> [--type game|rendering] [--longest <n>] [RANGE] [--limit <n>]
  uasset utrace index intervals <target> RANGE [--thread <id>] [--search <text>] [--limit <n>] [--overview]
  uasset utrace index timers <target> RANGE [--thread <id>] [--search <text>] [--limit <n>] [--group-by identity|timer]
  uasset utrace index instances <target> SCOPE [RANGE] [--thread <id>] [--limit <n>] [--max-ancestors <n>]
  uasset utrace index callers <target> SCOPE [RANGE] [--thread <id>] [--limit <n>]
  uasset utrace index tree <target> RANGE [--thread <id>|--thread-name <name>] [--max-depth <n>] [--max-children <n>] [--max-nodes <n>]
  uasset utrace index bookmarks <target> [RANGE] [--limit <n>]
  uasset utrace index logs <target> [RANGE] [--limit <n>]
  uasset utrace index verify <trace> [--scope <name>]... [--max-frames <n>]

The index format is EXPERIMENTAL (format version 1) and may change without
migration. `build` writes <trace>.utidx next to the trace by default.

Target:
  <trace>.utrace         Uses <trace>.utrace.utidx (or --index <path>) and checks
                         that the trace still matches the index.
  <index>.utidx          Uses the index; checks the trace next to it when present.

RANGE (half-open [start, end)):
  --frame <n> [--frame-type game|rendering]   One frame by frame number.
  --longest-frame [--frame-type ...]          The longest frame.
  --start-cycle <n> --end-cycle <n>           Raw cycles.
  --start-ms <x> --end-ms <y>                 Milliseconds from the first CPU event.

SCOPE:
  --scope <name>           Exact timer name.
  --scope-contains <text>  Case-insensitive substring.
  --spec-id <id>           Timer spec id.

Common options:
  --index <path>                       Index path when the target is a trace.
  --source-check sampled|full|none     Staleness check (default: sampled, about 68 KiB read).
  --format text|json                   Output format (default: text).

Every query reports the range requests and bytes it read. Exit code 8 means
the index is stale for the trace next to it.
";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Subcommand {
    Build,
    Info,
    Frames,
    Intervals,
    Timers,
    Instances,
    Callers,
    Tree,
    Bookmarks,
    Logs,
    Verify,
}

impl Subcommand {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "build" => Self::Build,
            "info" => Self::Info,
            "frames" => Self::Frames,
            "intervals" => Self::Intervals,
            "timers" => Self::Timers,
            "instances" => Self::Instances,
            "callers" => Self::Callers,
            "tree" => Self::Tree,
            "bookmarks" => Self::Bookmarks,
            "logs" => Self::Logs,
            "verify" => Self::Verify,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Info => "info",
            Self::Frames => "frames",
            Self::Intervals => "intervals",
            Self::Timers => "timers",
            Self::Instances => "instances",
            Self::Callers => "callers",
            Self::Tree => "tree",
            Self::Bookmarks => "bookmarks",
            Self::Logs => "logs",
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
    compress: bool,
    source_check: Option<SourceCheckMode>,
    range: Option<RangeArg>,
    frame_type: FrameType,
    thread: Option<u16>,
    thread_name: Option<String>,
    search: Option<String>,
    limit: Option<usize>,
    overview: bool,
    group_by: TimerGrouping,
    scope: Option<ScopeSelector>,
    scopes: Vec<String>,
    longest: Option<usize>,
    max_ancestors: usize,
    max_depth: usize,
    max_children: usize,
    max_nodes: usize,
    max_frames: Option<usize>,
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
        compress: true,
        source_check: None,
        range: None,
        frame_type: FrameType::Game,
        thread: None,
        thread_name: None,
        search: None,
        limit: None,
        overview: false,
        group_by: TimerGrouping::Identity,
        scope: None,
        scopes: Vec::new(),
        longest: None,
        max_ancestors: DEFAULT_MAX_ANCESTORS,
        max_depth: 8,
        max_children: 8,
        max_nodes: 120,
        max_frames: None,
    };
    let mut target = None;
    let mut start_cycle = None;
    let mut end_cycle = None;
    let mut start_ms = None;
    let mut end_ms = None;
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
            "--no-compress" => options.compress = false,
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
            "--start-ms" => start_ms = Some(number::<f64>(&take(&mut index)?, flag)?),
            "--end-ms" => end_ms = Some(number::<f64>(&take(&mut index)?, flag)?),
            "--thread" => options.thread = Some(number(&take(&mut index)?, flag)?),
            "--thread-name" => options.thread_name = Some(take(&mut index)?),
            "--search" => options.search = Some(take(&mut index)?),
            "--limit" => options.limit = Some(number(&take(&mut index)?, flag)?),
            "--overview" => options.overview = true,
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
                options.scope = Some(ScopeSelector::SpecId(number(&take(&mut index)?, flag)?))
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
    let needs_range = matches!(
        subcommand,
        Subcommand::Intervals | Subcommand::Timers | Subcommand::Tree
    );
    if needs_range && options.range.is_none() {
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
    io: IoReport,
    result: T,
}

fn execute(options: &IndexOptions) -> Result<String, Failure> {
    match options.subcommand {
        Subcommand::Build => return build(options),
        Subcommand::Verify => return verify(options),
        _ => {}
    }
    let (index_path, trace_path) = locate(options);
    let started = Instant::now();
    let index = TraceIndex::open(CountingSource::new(FileSource::open(&index_path).map_err(
        |error| {
            Failure::Index(IndexError::Io(std::io::Error::new(
                error.kind(),
                format!("cannot open index {}: {error}", index_path.display()),
            )))
        },
    )?))?;
    let open = index.source().stats();
    let source_check = check_source(&index, options, trace_path.as_deref())?;
    let open_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let started = Instant::now();
    let rendered = match options.subcommand {
        Subcommand::Info => {
            let result = index.manifest();
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                result,
                |out| text_info(out, result),
            )?
        }
        Subcommand::Frames => {
            let result = frames(&index, options)?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| text_frames(out, &result),
            )?
        }
        Subcommand::Intervals => {
            let range = resolve_range(&index, options)?.expect("range required");
            let result = index.intervals(
                &CpuTimelineQuery {
                    // The timeline query keeps scopes that end at or after its
                    // start and begin at or before its end. Narrow by one cycle
                    // on each side so RANGE keeps its half-open meaning.
                    start_cycle: Some(
                        range
                            .start_cycle
                            .saturating_add(1)
                            .min(range.end_cycle.saturating_sub(1))
                            .max(range.start_cycle),
                    ),
                    end_cycle: Some(range.end_cycle.saturating_sub(1).max(range.start_cycle)),
                    thread_id: thread_id(&index, options)?,
                    search: options.search.clone(),
                    limit: Some(options.limit.unwrap_or(DEFAULT_ROW_LIMIT)),
                },
                options.overview,
            )?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
                    let _ = writeln!(
                        out,
                        "{} intervals overlap cycles {}..{}{}",
                        result.interval_count,
                        result.begin_cycle,
                        result.end_cycle,
                        if result.truncated { " (truncated)" } else { "" }
                    );
                    for interval in &result.intervals {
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
                },
            )?
        }
        Subcommand::Timers => {
            let range = resolve_range(&index, options)?.expect("range required");
            let result = index.timer_stats(&CpuTimerStatsQuery {
                group_by: options.group_by,
                start_cycle: Some(range.start_cycle),
                end_cycle: Some(range.end_cycle),
                thread_id: thread_id(&index, options)?,
                search: options.search.clone(),
                limit: Some(options.limit.unwrap_or(DEFAULT_ROW_LIMIT)),
            })?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
                    let _ = writeln!(
                        out,
                        "{} intervals, {} timers in cycles {}..{}{}",
                        result.interval_count,
                        result.distinct_timer_count,
                        result.begin_cycle,
                        result.end_cycle,
                        if result.truncated {
                            " (rows truncated)"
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
                },
            )?
        }
        Subcommand::Instances => {
            let range = resolve_range(&index, options)?;
            let result = index.instances(&InstanceQuery {
                scope: options.scope.clone().expect("scope required"),
                range,
                thread_id: thread_id(&index, options)?,
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
                max_ancestors: options.max_ancestors,
            })?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
                    let _ = writeln!(
                        out,
                        "{} instances of {} ({} ms total){}",
                        result.instance_count,
                        result.scope.names.join(", "),
                        ms_text(result.total_duration_ms),
                        if result.truncated {
                            format!(", longest {} listed", result.instances.len())
                        } else {
                            String::new()
                        }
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
                },
            )?
        }
        Subcommand::Callers => {
            let range = resolve_range(&index, options)?;
            let result = index.butterfly(&ButterflyQuery {
                scope: options.scope.clone().expect("scope required"),
                range,
                thread_id: thread_id(&index, options)?,
                limit: options.limit.unwrap_or(DEFAULT_ROW_LIMIT),
            })?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
                    let _ = writeln!(
                        out,
                        "{}: {} instances, {} ms inclusive, {} ms self (cycles {}..{})",
                        result.scope.names.join(", "),
                        result.instance_count,
                        ms_text(result.inclusive_ms),
                        ms_text(result.self_ms),
                        result.range.start_cycle,
                        result.range.end_cycle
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
                },
            )?
        }
        Subcommand::Tree => {
            let range = resolve_range(&index, options)?.expect("range required");
            let thread_id = match thread_id(&index, options)? {
                Some(thread) => thread,
                None => game_thread(&index)?,
            };
            let result = index.call_tree(&CallTreeQuery {
                range,
                thread_id,
                max_depth: options.max_depth,
                max_children: options.max_children,
                max_nodes: options.max_nodes,
            })?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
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
                },
            )?
        }
        Subcommand::Bookmarks => {
            let range = resolve_range(&index, options)?;
            let result = index.bookmarks(range, options.limit.unwrap_or(100))?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
                    let _ = writeln!(
                        out,
                        "{} bookmarks{}",
                        result.bookmark_count,
                        if result.truncated { " (truncated)" } else { "" }
                    );
                    for row in &result.bookmarks {
                        let _ = writeln!(out, "  {:>14}  {}", row.cycle, row.message);
                    }
                },
            )?
        }
        Subcommand::Logs => {
            let range = resolve_range(&index, options)?;
            let result = index.logs(range, options.limit.unwrap_or(100))?;
            render(
                options,
                &index,
                &index_path,
                &source_check,
                open,
                open_ms,
                started,
                &result,
                |out| {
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
                            row.cycle, row.verbosity, row.category, row.format
                        );
                    }
                },
            )?
        }
        Subcommand::Build | Subcommand::Verify => unreachable!("handled above"),
    };
    Ok(rendered)
}

#[allow(clippy::too_many_arguments)]
fn render<T: Serialize>(
    options: &IndexOptions,
    index: &TraceIndex<CountingSource<FileSource>>,
    index_path: &Path,
    source_check: &SourceCheck,
    open: ReadStats,
    open_ms: f64,
    started: Instant,
    result: T,
    text: impl FnOnce(&mut String),
) -> Result<String, Failure> {
    let query = index.source().stats().since(open);
    let query_ms = started.elapsed().as_secs_f64() * 1_000.0;
    match options.format {
        OutputFormat::Json => {
            let output = QueryOutput {
                schema_version: INDEX_SCHEMA_VERSION,
                status: "ok",
                command: options.subcommand.name(),
                index: index_path.to_string_lossy().into_owned(),
                source_check,
                io: IoReport {
                    open,
                    query,
                    query_profile: index.profile(),
                    open_ms,
                    query_ms,
                },
                result,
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
                "[index {}: open {} req / {} B in {:.2} ms; query {} req / {} B in {:.2} ms; source check {:?}]",
                index_path.display(),
                open.requests,
                open.bytes,
                open_ms,
                query.requests,
                query.bytes,
                query_ms,
                source_check.mode
            );
            Ok(out)
        }
    }
}

/// `(index, trace)` paths for a target.
fn locate(options: &IndexOptions) -> (PathBuf, Option<PathBuf>) {
    let target = &options.target;
    let is_index = target
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("utidx"));
    if is_index {
        let trace = target.with_extension("");
        (target.clone(), trace.is_file().then_some(trace))
    } else {
        (
            options
                .index
                .clone()
                .unwrap_or_else(|| default_index_path(target)),
            Some(target.clone()),
        )
    }
}

fn check_source(
    index: &TraceIndex<CountingSource<FileSource>>,
    options: &IndexOptions,
    trace: Option<&Path>,
) -> Result<SourceCheck, Failure> {
    let mode = options.source_check.unwrap_or(SourceCheckMode::Sampled);
    match trace {
        Some(trace) => Ok(index.check_source(trace, mode)?),
        None if matches!(options.source_check, Some(SourceCheckMode::Sampled | SourceCheckMode::Full)) => {
            Err(Failure::Usage(
                "the index's source trace is not next to it; pass the trace path or --source-check none".into(),
            ))
        }
        None => Ok(index.check_source(Path::new(""), SourceCheckMode::Skipped)?),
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
            "  frame {:<8} {:>14}..{:<14} {:>9} ms",
            frame.frame_number,
            frame.begin_cycle,
            frame.end_cycle,
            ms_text(frame.duration_ms)
        );
    }
}

fn text_info(out: &mut String, manifest: &utrace_parser::utrace_index::Manifest) {
    let _ = writeln!(
        out,
        "UTrace index format {} (experimental: {}), built by {}",
        manifest.format_version, manifest.experimental, manifest.builder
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
    let _ = writeln!(out, "sections:");
    for section in &manifest.sections {
        let _ = writeln!(
            out,
            "  {:<18} {:>12} B stored {:>12} B raw {:>10} items {:?}",
            format!("{:?}", section.kind),
            section.stored_len,
            section.raw_len,
            section.item_count,
            section.codec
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
    let report = build_index(
        &options.target,
        &output,
        BuildOptions {
            compress: options.compress,
        },
    )?;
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
                "built {} ({} bytes from a {}-byte trace) in {:.0} ms: decode {:.0} ms, finish {:.0} ms, write {:.0} ms",
                report.index_path,
                report.index_bytes,
                report.source_bytes,
                elapsed_ms,
                report.decode_ms,
                report.finish_ms,
                report.write_ms
            );
            let _ = writeln!(
                out,
                "{} scopes ({} ended; dashboard {}), {} threads, {} pages, {} frames, {} bookmarks, {} log messages",
                report.begin_count,
                report.completed_scope_count,
                report.dashboard_interval_count,
                report.thread_count,
                report.page_count,
                report.frame_count,
                report.bookmark_count,
                report.log_message_count
            );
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
