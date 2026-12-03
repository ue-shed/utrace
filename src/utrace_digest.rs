//! Compact, comparable digest of one UTrace capture.
//!
//! A digest carries the daily benchmark signal without the full capture: the
//! frame-time distribution, frame-time regimes, exhaustive per-thread scope
//! totals (bounded only in the rows emitted), pruned call trees for the
//! game, render and RHI threads, worker utilisation, and a short list of
//! frame windows worth slicing at full detail.
//!
//! The file is read and decompressed once. The decoded streams are then
//! dispatched twice: a light pass for annotations (cycle frequency, thread
//! names, bookmarks, logs, CPU metadata ids) and the CPU pass. The analysis
//! range can come from bookmarks, and CPU batches are flushed late, so scopes
//! before a bookmark are routinely dispatched after it (and metadata scopes
//! before their registration); resolving the range and the metadata map first
//! keeps CPU attribution exact while every interval is aggregated as it
//! streams. See `docs/utrace-digest.md` for the output contract.

use std::cell::RefCell;
use std::fmt;

use rustc_hash::FxHashMap;

mod annotations;
mod compare;
mod diff;
mod findings;
mod model;
mod regimes;
mod scopes;
#[cfg(not(target_arch = "wasm32"))]
mod streaming;
mod tables;
mod text;
mod windows;

pub use compare::{
    Attribution, BoundingThread, MATERIALITY_RULE, NotComparable, RateUnit, ScopeChange, ScopeMove,
    ScopeRate, Side, SpanComparison, SpanSummary, ThreadMoves, is_material,
};
pub use diff::{DiffError, DigestDiff, diff_digests, render_diff_text};
pub use findings::{
    Finding, FindingDetail, FindingSection, FrameProbe, LogMultiple, LookAt, MultipleOf, NamedRate,
    OutlierFrame, RegimeCores, RegimeShare, SaturatedThread, Severity, ThreadScope, ThresholdCheck,
    ThresholdTest,
};
pub use model::*;
pub use scopes::ScopeClass;
pub use text::{render_findings_text, render_text};

use crate::utrace::{DashboardOptions, TraceError, read_event_registry, stream_cpu_scope_events};
use crate::utrace_progress::ProgressiveFrameTiming;
use annotations::{Annotations, Bookmark};
use scopes::{CatalogSink, EventSink, ScopeAggregator, Segments};
use tables::{ReportContext, ThreadLabel};
use windows::{PickReason, pick_frames, windows_for};

const GAME_FRAME_TYPE: u8 = 0;
/// Bookmarks listed in the digest; the in-range count stays exact.
const MAX_EMITTED_BOOKMARKS: usize = 200;
/// Log points listed in the digest; the rest form a remainder row.
const MAX_EMITTED_LOG_POINTS: usize = 40;
/// Upper bound on `DigestOptions::max_regimes`.
pub const MAX_REGIMES: usize = 16;

/// One end of a requested analysis range.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RangeBoundRequest {
    Cycle(u64),
    /// Substring of a rendered bookmark message. The start uses the first
    /// match; the end uses the first match after the start.
    Bookmark(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DigestOptions {
    /// `None`: the first completed Game frame begin (or the first CPU event).
    pub start: Option<RangeBoundRequest>,
    /// `None`: the last completed Game frame end (or the last CPU event).
    pub end: Option<RangeBoundRequest>,
    /// Rows per game, render and RHI thread table: top N by self time plus
    /// top N by inclusive time. Other threads use half of N, rounded up.
    pub top_rows: usize,
    /// Call-tree nodes below this share of the thread's traced time are pruned.
    pub tree_min_share: f64,
    pub max_regimes: usize,
    /// Which scope rows the timer tables emit; findings always use every row.
    pub rows: RowMode,
}

impl Default for DigestOptions {
    fn default() -> Self {
        Self {
            start: None,
            end: None,
            top_rows: 10,
            tree_min_share: 0.01,
            max_regimes: 6,
            rows: RowMode::Top,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RangeEdge {
    Start,
    End,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RangeError {
    BookmarkNotFound { edge: RangeEdge, query: String },
    Empty { start_cycle: u64, end_cycle: u64 },
}

#[derive(Debug)]
#[non_exhaustive]
pub enum DigestError {
    Trace(TraceError),
    Range(RangeError),
    /// The capture has no `$Trace.NewTrace` cycle frequency.
    MissingCycleFrequency,
}

impl fmt::Display for DigestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Trace(error) => write!(formatter, "{error}"),
            Self::Range(RangeError::BookmarkNotFound { edge, query }) => write!(
                formatter,
                "no bookmark matching {query:?} for the range {}",
                match edge {
                    RangeEdge::Start => "start",
                    RangeEdge::End => "end (after the start)",
                }
            ),
            Self::Range(RangeError::Empty {
                start_cycle,
                end_cycle,
            }) => write!(
                formatter,
                "analysis range is empty: start {start_cycle} is not before end {end_cycle}"
            ),
            Self::MissingCycleFrequency => {
                formatter.write_str("capture has no cycle frequency ($Trace.NewTrace)")
            }
        }
    }
}

impl std::error::Error for DigestError {}

impl From<TraceError> for DigestError {
    fn from(error: TraceError) -> Self {
        Self::Trace(error)
    }
}

impl From<RangeError> for DigestError {
    fn from(error: RangeError) -> Self {
        Self::Range(error)
    }
}

pub(crate) fn round_ms(value: f64) -> f64 {
    // `+ 0.0` turns a negative zero (a tiny negative difference) into zero.
    (value * 1_000.0).round() / 1_000.0 + 0.0
}

pub(crate) fn cycles_to_ms(cycles: f64, frequency: u64) -> f64 {
    round_ms(cycles * 1_000.0 / frequency as f64)
}

pub(crate) fn per_frame_ms(cycles: u64, frames: usize, frequency: u64) -> Option<f64> {
    (frames > 0).then(|| cycles_to_ms(cycles as f64 / frames as f64, frequency))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GameFrame {
    begin: u64,
    end: u64,
    gpu_cycles: u64,
}

/// A resolved range edge; `None` cycle means "CPU event extent", filled in
/// after the CPU pass.
#[derive(Clone, Debug, PartialEq)]
struct ResolvedRange {
    start: Option<(u64, RangeBound)>,
    end: Option<(u64, RangeBound)>,
}

impl ResolvedRange {
    fn start_cycle(&self) -> u64 {
        self.start.as_ref().map_or(0, |(cycle, _)| *cycle)
    }

    fn end_cycle(&self) -> u64 {
        self.end.as_ref().map_or(u64::MAX, |(cycle, _)| *cycle)
    }
}

fn resolve_range(
    start: Option<&RangeBoundRequest>,
    end: Option<&RangeBoundRequest>,
    frames: &[GameFrame],
    bookmarks: &[Bookmark],
) -> Result<ResolvedRange, RangeError> {
    let start = match start {
        Some(RangeBoundRequest::Cycle(cycle)) => {
            Some((*cycle, RangeBound::ExplicitCycle { cycle: *cycle }))
        }
        Some(RangeBoundRequest::Bookmark(query)) => {
            let bookmark = bookmarks
                .iter()
                .find(|bookmark| bookmark.message.contains(query.as_str()))
                .ok_or_else(|| RangeError::BookmarkNotFound {
                    edge: RangeEdge::Start,
                    query: query.clone(),
                })?;
            Some((bookmark.cycle, bookmark_bound(query, bookmark)))
        }
        None => frames.first().map(|frame| {
            (
                frame.begin,
                RangeBound::FirstGameFrameBegin { cycle: frame.begin },
            )
        }),
    };
    let after = start.as_ref().map(|(cycle, _)| *cycle);
    let end = match end {
        Some(RangeBoundRequest::Cycle(cycle)) => {
            Some((*cycle, RangeBound::ExplicitCycle { cycle: *cycle }))
        }
        Some(RangeBoundRequest::Bookmark(query)) => {
            let bookmark = bookmarks
                .iter()
                .find(|bookmark| {
                    after.is_none_or(|after| bookmark.cycle > after)
                        && bookmark.message.contains(query.as_str())
                })
                .ok_or_else(|| RangeError::BookmarkNotFound {
                    edge: RangeEdge::End,
                    query: query.clone(),
                })?;
            Some((bookmark.cycle, bookmark_bound(query, bookmark)))
        }
        None => frames
            .last()
            .map(|frame| (frame.end, RangeBound::LastGameFrameEnd { cycle: frame.end })),
    };
    let range = ResolvedRange { start, end };
    if let (Some((start_cycle, _)), Some((end_cycle, _))) = (&range.start, &range.end) {
        if start_cycle >= end_cycle {
            return Err(RangeError::Empty {
                start_cycle: *start_cycle,
                end_cycle: *end_cycle,
            });
        }
    }
    Ok(range)
}

fn bookmark_bound(query: &str, bookmark: &Bookmark) -> RangeBound {
    RangeBound::Bookmark {
        query: query.to_owned(),
        message: bookmark.message.clone(),
        cycle: bookmark.cycle,
    }
}

/// Completed Game frames in begin order, each carrying the GPU work of every
/// published frame (any type) that began while it was the active Game frame.
fn game_frames(timings: &[ProgressiveFrameTiming]) -> Vec<GameFrame> {
    let mut frames = timings
        .iter()
        .filter(|timing| timing.frame_type == GAME_FRAME_TYPE)
        .map(|timing| GameFrame {
            begin: timing.begin_cycle,
            end: timing.end_cycle,
            gpu_cycles: 0,
        })
        .collect::<Vec<_>>();
    frames.sort_by_key(|frame| frame.begin);
    for timing in timings {
        let index = frames.partition_point(|frame| frame.begin <= timing.begin_cycle);
        if let Some(frame) = index.checked_sub(1).and_then(|index| frames.get_mut(index)) {
            frame.gpu_cycles = frame
                .gpu_cycles
                .saturating_add(timing.gpu_submitted_work_cycles);
        }
    }
    frames
}

fn thread_role(name: &str) -> ThreadRole {
    if name == "GameThread" {
        ThreadRole::Game
    } else if name.starts_with("RenderThread") {
        ThreadRole::Render
    } else if name == "RHIThread" {
        ThreadRole::Rhi
    } else if name.contains("Worker") || name.starts_with("TaskGraphThread") {
        ThreadRole::Worker
    } else {
        ThreadRole::Other
    }
}

/// Labels for every CPU thread id, disambiguating repeated names in id order.
fn thread_labels(
    annotations: &Annotations,
    cpu_threads: impl Iterator<Item = u16>,
) -> FxHashMap<u16, ThreadLabel> {
    let mut seen = FxHashMap::<String, usize>::default();
    let mut labels = FxHashMap::default();
    let mut ids = cpu_threads.collect::<Vec<_>>();
    ids.extend(
        annotations
            .thread_names
            .keys()
            .filter_map(|id| u16::try_from(*id).ok()),
    );
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        let label = match annotations.thread_names.get(&u32::from(id)) {
            Some(name) => {
                let count = seen.entry(name.clone()).or_default();
                *count += 1;
                ThreadLabel {
                    name: if *count == 1 {
                        name.clone()
                    } else {
                        format!("{name} #{count}")
                    },
                    role: thread_role(name),
                    source: ThreadNameSource::ThreadInfo,
                }
            }
            None => ThreadLabel {
                name: format!("thread {id}"),
                role: ThreadRole::Other,
                source: ThreadNameSource::CaptureLocalId,
            },
        };
        labels.insert(id, label);
    }
    labels
}

/// Individually timestamped annotations for the experimental trace index.
pub(crate) struct TimestampedAnnotations {
    /// `(cycle, rendered message)` in dispatch order.
    pub(crate) bookmarks: Vec<(u64, String)>,
    pub(crate) bookmarks_dropped: u64,
    /// `(cycle, log point, message rendered with its arguments)`.
    pub(crate) log_messages: Vec<(u64, u64, String)>,
    pub(crate) log_messages_dropped: u64,
    /// `(log point, category, verbosity, format string)`.
    pub(crate) log_points: Vec<(u64, String, crate::utrace::LogVerbosity, String)>,
}

/// Collect bookmarks and log messages with the digest's annotation pre-pass.
pub(crate) fn timestamped_annotations(
    header: &crate::utrace::TraceHeader,
    decoded: &crate::utrace::DecodedStreams,
) -> Result<TimestampedAnnotations, TraceError> {
    let events = read_event_registry(header, &decoded.streams)?;
    let annotations = annotations::collect(header, decoded, &events)?;
    Ok(TimestampedAnnotations {
        bookmarks: annotations
            .bookmarks
            .into_iter()
            .map(|bookmark| (bookmark.cycle, bookmark.message))
            .collect(),
        bookmarks_dropped: annotations.bookmarks_dropped,
        log_messages: annotations
            .log_messages
            .into_iter()
            .map(|message| {
                let format = annotations
                    .log_points
                    .get(&message.log_point)
                    .map_or("", |point| point.format.as_str());
                let rendered = message
                    .format_args
                    .and_then(|args| {
                        crate::utrace_format_args::render_format_message(format, &args)
                    })
                    .unwrap_or_else(|| format.to_owned());
                (message.cycle, message.log_point, rendered)
            })
            .collect(),
        log_messages_dropped: annotations.log_messages_dropped,
        log_points: annotations
            .log_points
            .into_iter()
            .map(|(point, spec)| (point, spec.category, spec.verbosity, spec.format))
            .collect(),
    })
}

/// Re-decode only the threads that had unclosed CPU scopes, stripping every
/// begin that never received a matching end before its thread's stream ended.
/// This keeps stack depth, recursion nesting, and call trees exact even when a
/// thread has thousands of unclosed scopes (e.g. gated-channel breadcrumbs).
fn reaggregate_threads_without_unclosed(
    aggregator: &mut ScopeAggregator,
    affected_threads: &[u16],
    transport: &DigestTransport<'_>,
    events: &[crate::utrace::EventTypeInfo],
    prologue: Option<&crate::utrace::TracePrologue>,
    frequency: u64,
) -> Result<(), crate::utrace::TraceError> {
    let registry = events
        .iter()
        .map(|event| (event.uid, event))
        .collect::<std::collections::BTreeMap<_, _>>();
    let max_uid = events.iter().map(|event| event.uid).max().unwrap_or(0);
    let mut cpu_batches = vec![None; usize::from(max_uid) + 1];
    for event in events {
        if event.logger == "CpuProfiler" && event.event == "EventBatchV3" {
            cpu_batches[usize::from(event.uid)] = Some(event);
        }
    }
    let prologue_start = prologue.map(|p| p.start_cycle);
    for &thread_id in affected_threads {
        let Some(stream) = transport.decoded.streams.get(&thread_id) else {
            continue;
        };
        let mut decoder = crate::utrace::ProgressiveCpuTimelineDecoder::new();
        crate::utrace_dispatch::visit_normal_thread_events(thread_id, stream, &registry, |raw| {
            if let Some(event) = cpu_batches.get(usize::from(raw.uid)).copied().flatten() {
                decoder.record_event_batch(
                    event,
                    raw.data,
                    thread_id,
                    raw.scope_cycle.or(prologue_start),
                    Some(frequency),
                )?;
            }
            Ok(())
        })?;
        let timeline = decoder
            .finish()
            .finish(transport.source_identity, Some(frequency));
        let dropped = timeline.unterminated_scopes_dropped();
        aggregator.reaggregate_thread_with_events(thread_id, dropped, |agg| {
            timeline.for_each_thread_entry(thread_id, |cycle, timer| match timer {
                Some(timer) => agg.begin_thread_replay(thread_id, cycle, timer),
                None => agg.end_thread_replay(thread_id, cycle),
            });
            Ok(())
        })?;
    }
    Ok(())
}

/// Build a digest from a complete in-memory capture.
pub fn digest(source: &[u8], options: &DigestOptions) -> Result<TraceDigest, DigestError> {
    digest_with_config(
        source,
        options,
        crate::utrace_streams::StreamDecodeConfig::memory(),
    )
}

/// Build a digest with explicit decoded-stream storage and byte-limit settings.
pub fn digest_with_config(
    source: &[u8],
    options: &DigestOptions,
    stream_config: crate::utrace_streams::StreamDecodeConfig,
) -> Result<TraceDigest, DigestError> {
    #[cfg(not(target_arch = "wasm32"))]
    if stream_config.storage == crate::utrace_streams::StreamStorage::TempFiles {
        return streaming::digest_streaming(source, options, stream_config.max_decoded_bytes);
    }
    let mut session = crate::utrace_session::DashboardSession::new(DashboardOptions::default())
        .with_stream_config(stream_config);
    for chunk in source.chunks(crate::utrace_session::MAX_PUSH_CHUNK_BYTES) {
        session.push_chunk(chunk)?;
    }
    let transport = session.finish_transport()?;
    digest_from_parts(
        &DigestTransport {
            header: &transport.header,
            decoded: &transport.decoded,
            frame_timing: &transport.frame_timing,
            source_identity: transport.source_identity,
        },
        options,
    )
}

/// Borrowed transport a digest is computed from.
pub(crate) struct DigestTransport<'a> {
    pub(crate) header: &'a crate::utrace::TraceHeader,
    pub(crate) decoded: &'a crate::utrace::DecodedStreams,
    pub(crate) frame_timing: &'a crate::utrace_progress::FrameTimingDashboard,
    pub(crate) source_identity: crate::utrace_timeline::SourceIdentity,
}

/// Build a digest from already decoded streams (the trace index embeds one).
// The body predates the borrowed transport and is kept unchanged.
#[allow(clippy::needless_borrow)]
pub(crate) fn digest_from_parts(
    transport: &DigestTransport<'_>,
    options: &DigestOptions,
) -> Result<TraceDigest, DigestError> {
    let events = read_event_registry(transport.header, &transport.decoded.streams)?;
    let mut annotations = annotations::collect(&transport.header, &transport.decoded, &events)?;
    let frequency = annotations
        .prologue
        .as_ref()
        .map(|prologue| prologue.cycle_frequency)
        .filter(|frequency| *frequency > 0)
        .ok_or(DigestError::MissingCycleFrequency)?;

    let all_frames = game_frames(&transport.frame_timing.frames);
    let range = resolve_range(
        options.start.as_ref(),
        options.end.as_ref(),
        &all_frames,
        &annotations.bookmarks,
    )?;
    let first_in_range = all_frames.partition_point(|frame| frame.begin < range.start_cycle());
    let frames = all_frames[first_in_range..]
        .iter()
        .take_while(|frame| frame.end <= range.end_cycle())
        .copied()
        .collect::<Vec<_>>();
    let durations = frames
        .iter()
        .map(|frame| frame.end - frame.begin)
        .collect::<Vec<_>>();
    let max_regimes = options.max_regimes.clamp(1, MAX_REGIMES);
    let split = regimes::detect_regimes(&durations, max_regimes);

    // Regime spans tile the range: internal boundaries are first-frame begins.
    let mut bounds = vec![range.start_cycle()];
    bounds.extend(
        split
            .starts
            .iter()
            .skip(1)
            .map(|start| frames[*start].begin),
    );
    bounds.push(range.end_cycle());
    let segments = Segments::new(bounds);

    let pre_labels = thread_labels(&annotations, std::iter::empty());
    let tree_threads = pre_labels
        .iter()
        .filter(|(_, label)| {
            matches!(
                label.role,
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
            )
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let regime_spans = split
        .starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = split.starts.get(index + 1).copied().unwrap_or(frames.len());
            (*start, end - start)
        })
        .collect::<Vec<_>>();
    // Outlier frames are known from durations alone, so the worst are probed
    // during the CPU pass.
    let outliers = findings::plan_outliers(&durations, &regime_spans, frequency);
    let mut aggregator = ScopeAggregator::new(
        segments,
        tree_threads,
        std::mem::take(&mut annotations.metadata_specs),
    );
    aggregator.set_probes(
        outliers
            .probed
            .iter()
            .map(|frame| (frames[*frame].begin, frames[*frame].end))
            .collect(),
    );
    let aggregator = RefCell::new(aggregator);
    let cpu = stream_cpu_scope_events(
        &transport.header,
        &transport.decoded,
        &events,
        &mut CatalogSink(&aggregator),
        &mut EventSink(&aggregator),
    )?;
    let mut aggregator = aggregator.into_inner();
    let affected = aggregator.threads_with_unterminated();
    if !affected.is_empty() {
        reaggregate_threads_without_unclosed(
            &mut aggregator,
            &affected,
            transport,
            &events,
            annotations.prologue.as_ref(),
            frequency,
        )?;
    }
    let aggregate = aggregator.finish();
    finalize_digest(
        DigestInputs {
            header: transport.header,
            source_identity: transport.source_identity,
            frequency,
            annotations,
            all_frames: &all_frames,
            first_in_range,
            range,
            frames: &frames,
            durations: &durations,
            regime_spans: &regime_spans,
            max_regimes,
            regimes_capped: split.capped,
            outliers: &outliers,
            aggregate,
            cpu_batches: cpu.batches,
        },
        options,
    )
}

struct DigestInputs<'a> {
    header: &'a crate::utrace::TraceHeader,
    source_identity: crate::utrace_timeline::SourceIdentity,
    frequency: u64,
    annotations: annotations::Annotations,
    all_frames: &'a [GameFrame],
    first_in_range: usize,
    range: ResolvedRange,
    frames: &'a [GameFrame],
    durations: &'a [u64],
    regime_spans: &'a [(usize, usize)],
    max_regimes: usize,
    regimes_capped: bool,
    outliers: &'a findings::OutlierPlan,
    aggregate: scopes::ScopeAggregate,
    cpu_batches: crate::utrace::CpuBatchSummary,
}

fn finalize_digest(
    inputs: DigestInputs<'_>,
    options: &DigestOptions,
) -> Result<TraceDigest, DigestError> {
    let DigestInputs {
        header,
        source_identity,
        frequency,
        annotations,
        all_frames,
        first_in_range,
        range,
        frames,
        durations,
        regime_spans,
        max_regimes,
        regimes_capped,
        outliers,
        aggregate,
        cpu_batches,
    } = inputs;

    let start_cycle = range
        .start
        .as_ref()
        .map_or(aggregate.first_cycle.unwrap_or(0), |(cycle, _)| *cycle);
    let end_cycle = range
        .end
        .as_ref()
        .map_or(aggregate.last_cycle.unwrap_or(0), |(cycle, _)| *cycle);
    if start_cycle >= end_cycle {
        return Err(RangeError::Empty {
            start_cycle,
            end_cycle,
        }
        .into());
    }
    let effective = |bound: u64| bound.clamp(start_cycle, end_cycle);
    let segment_cycles = aggregate
        .segments
        .bounds()
        .windows(2)
        .map(|pair| effective(pair[1]) - effective(pair[0]))
        .collect::<Vec<_>>();
    let segment_frames = if regime_spans.is_empty() {
        vec![0]
    } else {
        regime_spans.iter().map(|(_, count)| *count).collect()
    };

    let labels = thread_labels(&annotations, aggregate.threads.iter().map(|(id, _)| *id));
    let context = ReportContext {
        frequency,
        top_rows: options.top_rows.max(1),
        rows: match options.rows {
            RowMode::Complete { min_share } => RowMode::Complete {
                min_share: min_share.clamp(0.0, 1.0),
            },
            mode => mode,
        },
        tree_min_share: options.tree_min_share.clamp(0.0, 1.0),
        segment_frames: &segment_frames,
        segment_cycles: &segment_cycles,
        range_frames: frames.len(),
        range_cycles: end_cycle - start_cycle,
        regimes: !regime_spans.is_empty(),
    };
    let ms = |cycles: u64| cycles_to_ms(cycles as f64, frequency);

    let regimes = regime_spans
        .iter()
        .enumerate()
        .map(|(index, &(first, count))| {
            let run = &durations[first..first + count];
            let jitter = round_ms(regimes::jitter(run));
            let gpu = frames[first..first + count]
                .iter()
                .map(|frame| frame.gpu_cycles)
                .sum::<u64>();
            let bounds = aggregate.segments.bounds();
            Regime {
                index,
                first_frame: first,
                frame_count: count,
                start_cycle: effective(bounds[index]),
                end_cycle: effective(bounds[index + 1]),
                duration_ms: ms(segment_cycles[index]),
                frame_time: regimes::frame_stats(run, frequency)
                    .expect("regimes hold at least one frame"),
                jitter,
                variability: if regimes::is_variable(jitter) {
                    Variability::Variable
                } else {
                    Variability::Steady
                },
                gpu_submitted_work_ms_per_frame: cycles_to_ms(gpu as f64 / count as f64, frequency),
            }
        })
        .collect::<Vec<_>>();

    let windows = windows_for(pick_frames(durations, regime_spans), |frame| {
        let global = first_in_range + frame;
        match all_frames.get(global + 1) {
            Some(following) => (all_frames[global].begin, following.end, true),
            None => (all_frames[global].begin, all_frames[global].end, false),
        }
    })
    .into_iter()
    .map(|window| SelectedWindow {
        start_cycle: window.start,
        end_cycle: window.end,
        window: format!("{}:{}", window.start, window.end),
        duration_ms: ms(window.end - window.start),
        frames: window.picks.iter().map(|pick| pick.frame).collect(),
        includes_following_frame: window.includes_following_frame,
        reasons: window
            .picks
            .iter()
            .flat_map(|pick| {
                let frame_ms = ms(durations[pick.frame]);
                pick.reasons.iter().map(move |reason| match *reason {
                    PickReason::RegimeRepresentative { regime, median } => {
                        WindowReason::RegimeRepresentative {
                            regime,
                            frame: pick.frame,
                            frame_ms,
                            regime_median_ms: ms(median),
                        }
                    }
                    PickReason::Worst => WindowReason::WorstFrame {
                        frame: pick.frame,
                        frame_ms,
                    },
                    PickReason::NearP95 { p95 } => WindowReason::NearP95 {
                        frame: pick.frame,
                        frame_ms,
                        p95_ms: ms(p95),
                    },
                })
            })
            .collect(),
    })
    .collect();

    let findings = findings::from_pass(&findings::DigestPass {
        range: (start_cycle, end_cycle),
        frames,
        durations,
        regime_spans,
        regimes: &regimes,
        aggregate: &aggregate,
        labels: &labels,
        context: &context,
        outliers,
        annotations: &annotations,
    });

    let threads = tables::thread_timers(&aggregate, &labels, &context);
    let call_trees = tables::call_trees(&aggregate, &labels, &context);
    let workers = tables::workers(&aggregate, &labels, &context);
    let in_range = |cycle: u64| cycle >= start_cycle && cycle < end_cycle;
    let annotation_section = annotation_section(&annotations, in_range);

    let unterminated = aggregate
        .threads
        .iter()
        .map(|(_, thread)| thread.unterminated())
        .sum();
    let decode = DecodeEvidence {
        cpu_scope_begins: aggregate.begins,
        cpu_scope_ends: aggregate.ends,
        unmatched_ends: aggregate
            .threads
            .iter()
            .map(|(_, t)| t.unmatched_ends)
            .sum(),
        unterminated_scopes: unterminated,
        stack_overflow_scopes: aggregate
            .threads
            .iter()
            .map(|(_, t)| t.stack_overflow_scopes)
            .sum(),
        tree_depth_folds: aggregate
            .threads
            .iter()
            .filter_map(|(_, t)| t.tree.as_ref().map(|tree| tree.depth_folds))
            .sum(),
        tree_node_cap_folds: aggregate
            .threads
            .iter()
            .filter_map(|(_, t)| t.tree.as_ref().map(|tree| tree.node_cap_folds))
            .sum(),
        unresolved_scope_begins: aggregate.unresolved_begins,
        metadata_ids_dropped: annotations.metadata_ids_dropped,
        provider_unmatched_ends: cpu_batches.unmatched_ends,
        provider_coroutine_records: cpu_batches.coroutine_records,
        provider_implausible_durations: cpu_batches.implausible_duration_count,
        bookmarks_dropped: annotations.bookmarks_dropped,
        log_messages_dropped: annotations.log_messages_dropped,
    };

    let prologue = annotations.prologue.as_ref();
    Ok(TraceDigest {
        schema: DIGEST_SCHEMA,
        schema_version: DIGEST_SCHEMA_VERSION,
        capture: CaptureInfo {
            source_bytes: source_identity.source_bytes,
            source_fingerprint: format!("fnv1a64:{:016x}", source_identity.fingerprint),
            protocol: header.protocol,
            cycle_frequency: frequency,
            start_cycle: prologue.map(|prologue| prologue.start_cycle),
            start_date_time: prologue.and_then(|prologue| prologue.start_date_time),
            cpu_first_cycle: aggregate.first_cycle,
            cpu_last_cycle: aggregate.last_cycle,
            completed_game_frames: all_frames.len(),
            session: annotations.session.clone(),
        },
        range: AnalysisRange {
            start_cycle,
            end_cycle,
            duration_ms: ms(end_cycle - start_cycle),
            start: range.start.map_or(
                RangeBound::CpuEventExtent { cycle: start_cycle },
                |(_, bound)| bound,
            ),
            end: range.end.map_or(
                RangeBound::CpuEventExtent { cycle: end_cycle },
                |(_, bound)| bound,
            ),
        },
        frames: FrameTable {
            count: frames.len(),
            begin_cycle: frames.iter().map(|frame| frame.begin).collect(),
            duration_ms: durations.iter().map(|duration| ms(*duration)).collect(),
            gpu_submitted_work_ms: frames.iter().map(|frame| ms(frame.gpu_cycles)).collect(),
            stats: regimes::frame_stats(durations, frequency),
        },
        regimes: RegimeSection {
            method: "l1_binary_segmentation_ln_frame_time",
            max_regimes,
            capped: regimes_capped,
            regimes,
        },
        findings,
        windows,
        threads,
        call_trees,
        workers,
        annotations: annotation_section,
        decode,
    })
}

/// Stable identity of a log point: category, verbosity and format text.
fn log_group_key(
    annotations: &Annotations,
    log_point: u64,
) -> (String, crate::utrace::LogVerbosity, String) {
    let spec = annotations.log_points.get(&log_point);
    (
        spec.map_or_else(String::new, |spec| spec.category.clone()),
        spec.map_or(crate::utrace::LogVerbosity::Unknown, |spec| spec.verbosity),
        spec.map_or_else(
            || "<unresolved log point>".to_owned(),
            |spec| spec.format.clone(),
        ),
    )
}

fn annotation_section(
    annotations: &Annotations,
    in_range: impl Fn(u64) -> bool,
) -> AnnotationSection {
    let bookmarks = annotations
        .bookmarks
        .iter()
        .filter(|bookmark| in_range(bookmark.cycle))
        .collect::<Vec<_>>();
    let mut counts = FxHashMap::<u64, u64>::default();
    let mut in_range_logs = 0_u64;
    for message in &annotations.log_messages {
        if in_range(message.cycle) {
            in_range_logs += 1;
            *counts.entry(message.log_point).or_default() += 1;
        }
    }
    // Group by the stable spec text, not the capture-local log point address.
    let mut grouped = FxHashMap::<(String, String, u8), LogPointCount>::default();
    for (log_point, count) in counts {
        let (category, verbosity, format) = log_group_key(annotations, log_point);
        grouped
            .entry((category.clone(), format.clone(), verbosity as u8))
            .or_insert_with(|| LogPointCount {
                category,
                verbosity,
                format,
                count: 0,
            })
            .count += count;
    }
    let mut rows = grouped.into_values().collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.category.cmp(&right.category))
            .then_with(|| left.format.cmp(&right.format))
    });
    let total = rows.len();
    let remainder = (total > MAX_EMITTED_LOG_POINTS).then(|| LogRemainder {
        log_points: total - MAX_EMITTED_LOG_POINTS,
        count: rows[MAX_EMITTED_LOG_POINTS..]
            .iter()
            .map(|row| row.count)
            .sum(),
    });
    rows.truncate(MAX_EMITTED_LOG_POINTS);
    AnnotationSection {
        bookmarks: BookmarkSection {
            in_range: bookmarks.len(),
            truncated: bookmarks.len() > MAX_EMITTED_BOOKMARKS,
            bookmarks: bookmarks
                .iter()
                .take(MAX_EMITTED_BOOKMARKS)
                .map(|bookmark| BookmarkEntry {
                    cycle: bookmark.cycle,
                    message: bookmark.message.clone(),
                })
                .collect(),
        },
        logs: LogSection {
            in_range: in_range_logs,
            evidence: if remainder.is_some() {
                RowEvidence::BoundedTopN {
                    emitted: MAX_EMITTED_LOG_POINTS,
                    total,
                }
            } else {
                RowEvidence::Exact
            },
            log_points: rows,
            remainder,
        },
    }
}

#[cfg(test)]
mod tests;
