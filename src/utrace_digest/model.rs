//! Stable, comparable JSON shape of a UTrace digest.
//!
//! Field names are part of the contract: two digests from different runs are
//! compared by scope name plus thread name, never by capture-local ids. Times
//! are milliseconds rounded to microseconds; cycle values are kept only where
//! a consumer needs them to address the capture (frame starts, windows).

use serde::{Deserialize, Serialize};

use super::findings::FindingSection;
use crate::utrace::{LogVerbosity, SessionInfo};

/// Schema identifier embedded in every digest.
pub const DIGEST_SCHEMA: &str = "utrace-digest";
/// Bumped whenever a field is renamed, removed, or changes meaning.
///
/// Version 2 added `findings`, `workers.all_workers`, the
/// `complete_above_threshold` row evidence, and classifies scopes containing
/// `MaxTickRate` as waiting.
pub const DIGEST_SCHEMA_VERSION: u32 = 2;

/// Thread name of the table that sums every worker thread.
pub const ALL_WORKERS: &str = "all workers";
/// Default `RowMode::Complete` threshold: scopes with at least 10 us of self
/// or inclusive time per second of span.
pub const COMPLETE_MIN_SHARE: f64 = 0.000_01;

/// Which scope rows each timer table emits. Totals are exhaustive either way.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum RowMode {
    /// Top N by self time plus top N by inclusive time (`--top`).
    #[default]
    Top,
    /// Every scope whose self or inclusive time reaches `min_share` of the
    /// span, for comparing runs. Per-worker tables stay top-N; the
    /// all-workers table is complete.
    Complete { min_share: f64 },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceDigest {
    pub schema: &'static str,
    pub schema_version: u32,
    pub capture: CaptureInfo,
    pub range: AnalysisRange,
    pub frames: FrameTable,
    pub regimes: RegimeSection,
    pub findings: FindingSection,
    pub windows: Vec<SelectedWindow>,
    pub threads: Vec<ThreadTimers>,
    pub call_trees: Vec<CallTreeDigest>,
    pub workers: WorkerSection,
    pub annotations: AnnotationSection,
    pub decode: DecodeEvidence,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureInfo {
    pub source_bytes: u64,
    /// FNV-1a over the whole source, the same identity the timeline index uses.
    pub source_fingerprint: String,
    pub protocol: u8,
    pub cycle_frequency: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date_time: Option<f64>,
    /// First and last cycle seen in CPU scope events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_first_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_last_cycle: Option<u64>,
    pub completed_game_frames: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
}

/// The half-open cycle range every table in the digest describes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AnalysisRange {
    pub start_cycle: u64,
    pub end_cycle: u64,
    pub duration_ms: f64,
    pub start: RangeBound,
    pub end: RangeBound,
}

/// How one end of the analysis range was chosen.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum RangeBound {
    ExplicitCycle {
        cycle: u64,
    },
    Bookmark {
        query: String,
        message: String,
        cycle: u64,
    },
    FirstGameFrameBegin {
        cycle: u64,
    },
    LastGameFrameEnd {
        cycle: u64,
    },
    /// No frames and no explicit bound: the first or last CPU event cycle.
    CpuEventExtent {
        cycle: u64,
    },
}

/// Every completed Game frame fully inside the range, column-oriented.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FrameTable {
    pub count: usize,
    pub begin_cycle: Vec<u64>,
    pub duration_ms: Vec<f64>,
    /// GPU work submitted while the frame was the active Game frame. This is
    /// the progressive provider's per-frame sum of GPU work durations grouped
    /// by CPU submit time, so overlapping queues can exceed the frame time.
    pub gpu_submitted_work_ms: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<FrameStats>,
}

/// Frame-time distribution. Percentiles use the nearest-rank method.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameStats {
    pub count: usize,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RegimeSection {
    pub method: &'static str,
    pub max_regimes: usize,
    /// True when another accepted split was refused by `max_regimes`.
    pub capped: bool,
    pub regimes: Vec<Regime>,
}

/// A contiguous stretch of frames with similar frame time. Regime cycle spans
/// partition the analysis range: the first starts at the range start, each
/// later one at its first frame, and the last ends at the range end.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Regime {
    pub index: usize,
    pub first_frame: usize,
    pub frame_count: usize,
    pub start_cycle: u64,
    pub end_cycle: u64,
    pub duration_ms: f64,
    pub frame_time: FrameStats,
    /// Robust frame-to-frame noise of ln(frame time); about the relative jitter.
    pub jitter: f64,
    pub variability: Variability,
    pub gpu_submitted_work_ms_per_frame: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum Variability {
    Steady,
    Variable,
}

/// A half-open cycle range worth keeping at full detail.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SelectedWindow {
    pub start_cycle: u64,
    pub end_cycle: u64,
    /// `<start_cycle>:<end_cycle>`, ready for the slicer's `--window` flag.
    pub window: String,
    pub duration_ms: f64,
    /// Frame-table indices of the chosen frames inside this window.
    pub frames: Vec<usize>,
    /// False when the chosen frame was the last Game frame in the capture, so
    /// the window could not be extended through a following frame.
    pub includes_following_frame: bool,
    pub reasons: Vec<WindowReason>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowReason {
    RegimeRepresentative {
        regime: usize,
        frame: usize,
        frame_ms: f64,
        regime_median_ms: f64,
    },
    WorstFrame {
        frame: usize,
        frame_ms: f64,
    },
    NearP95 {
        frame: usize,
        frame_ms: f64,
        p95_ms: f64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ThreadRole {
    Game,
    Render,
    Rhi,
    Worker,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ThreadNameSource {
    /// Name from `$Trace.ThreadInfo`, suffixed ` #n` only when names repeat.
    ThreadInfo,
    /// No ThreadInfo: the name embeds a capture-local id and will not match
    /// across runs.
    CaptureLocalId,
}

/// Exhaustive per-thread scope totals for the range and for each regime.
/// `regimes` is empty when the range holds fewer than two regimes, because
/// the single regime table would repeat `range`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ThreadTimers {
    pub thread: String,
    pub role: ThreadRole,
    pub name_source: ThreadNameSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unterminated_scopes_dropped: Option<u64>,
    pub range: TimerTable,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regimes: Vec<TimerTable>,
}

/// Scope rows for one thread over one span.
///
/// `traced_ms` is the time with at least one scope open and equals the sum of
/// every scope's self time, so `sum(rows.self_ms) + remainder.self_ms ==
/// traced_ms` up to rounding. Inclusive time counts only the outermost
/// occurrence of a recursive scope and is clipped to the span.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerTable {
    pub frames: usize,
    pub calls: u64,
    pub traced_ms: f64,
    pub busy_ms: f64,
    pub waiting_ms: f64,
    pub looking_for_work_ms: f64,
    pub evidence: RowEvidence,
    pub rows: Vec<TimerRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remainder: Option<TimerRemainder>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerRow {
    pub name: String,
    pub calls: u64,
    pub incl_ms: f64,
    pub self_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls_per_frame: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incl_ms_per_frame: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_ms_per_frame: Option<f64>,
}

/// Everything not emitted as a row. Inclusive time is omitted because it is
/// not additive across scopes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerRemainder {
    pub rows: usize,
    pub calls: u64,
    pub self_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_ms_per_frame: Option<f64>,
}

/// Evidence grade, using the comparison contract's vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "grade", rename_all = "snake_case")]
pub enum RowEvidence {
    Exact,
    BoundedTopN {
        emitted: usize,
        total: usize,
    },
    /// Every scope whose self or inclusive time reaches `min_ms`
    /// (`min_share` of the span) is a row; an absent scope had less.
    CompleteAboveThreshold {
        min_share: f64,
        min_ms: f64,
        emitted: usize,
        total: usize,
    },
}

/// Call-path aggregate for one thread over one regime, pruned by share.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallTreeDigest {
    pub thread: String,
    pub role: ThreadRole,
    pub regime: usize,
    pub frames: usize,
    pub traced_ms: f64,
    pub min_share: f64,
    pub depth_limit: usize,
    pub aggregated_nodes: usize,
    pub evidence: TreeEvidence,
    /// Depth-first, children by descending inclusive time. `parent` indexes
    /// this array; roots have no parent.
    pub nodes: Vec<CallTreeNode>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "grade", rename_all = "snake_case")]
pub enum TreeEvidence {
    /// Every node at or above `min_share` is present.
    PrunedByShare,
    /// The emitted-node cap was hit before the share threshold.
    TruncatedLowerBound { emitted_node_cap: usize },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallTreeNode {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    pub depth: usize,
    pub kind: CallTreeNodeKind,
    pub name: String,
    pub calls: u64,
    pub incl_ms: f64,
    pub self_ms: f64,
    /// Inclusive time of children that fell below the share threshold.
    pub pruned_children_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incl_ms_per_frame: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_ms_per_frame: Option<f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CallTreeNodeKind {
    Scope,
    /// Every scope nested deeper than `depth_limit` folded into one node.
    DepthLimit,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerSection {
    /// Self-time classification rules applied to scope names.
    pub waiting_rule: &'static str,
    pub looking_for_work_rule: &'static str,
    pub worker_threads: Vec<String>,
    /// Scope rows summed over every worker thread. Work moves between
    /// individual workers from run to run, so runs compare through this.
    pub all_workers: WorkerRows,
    pub range: WorkerUtilisation,
    pub regimes: Vec<WorkerUtilisation>,
}

/// One timer table per span over all worker threads together. `regimes` is
/// empty when the range holds fewer than two regimes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerRows {
    pub thread: &'static str,
    pub range: TimerTable,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regimes: Vec<TimerTable>,
}

/// Traced worker time over a span, as average busy cores.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerUtilisation {
    pub duration_ms: f64,
    pub busy_ms: f64,
    pub busy_cores: f64,
    pub waiting_ms: f64,
    pub waiting_cores: f64,
    pub looking_for_work_ms: f64,
    pub looking_for_work_cores: f64,
    pub top_busy_scopes: Vec<NamedTime>,
    pub top_waiting_scopes: Vec<NamedTime>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NamedTime {
    pub name: String,
    pub self_ms: f64,
    pub cores: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AnnotationSection {
    pub bookmarks: BookmarkSection,
    pub logs: LogSection,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BookmarkSection {
    pub in_range: usize,
    pub truncated: bool,
    pub bookmarks: Vec<BookmarkEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BookmarkEntry {
    pub cycle: u64,
    pub message: String,
}

/// Log message counts within the range, grouped by log point.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogSection {
    pub in_range: u64,
    pub evidence: RowEvidence,
    pub log_points: Vec<LogPointCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remainder: Option<LogRemainder>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogPointCount {
    pub category: String,
    pub verbosity: LogVerbosity,
    pub format: String,
    pub count: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogRemainder {
    pub log_points: usize,
    pub count: u64,
}

/// Decode anomalies and every bound that clipped retained data.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DecodeEvidence {
    pub cpu_scope_begins: u64,
    pub cpu_scope_ends: u64,
    pub unmatched_ends: u64,
    pub unterminated_scopes: u64,
    pub stack_overflow_scopes: u64,
    pub tree_depth_folds: u64,
    pub tree_node_cap_folds: u64,
    pub unresolved_scope_begins: u64,
    pub metadata_ids_dropped: u64,
    pub provider_unmatched_ends: u64,
    pub provider_coroutine_records: u64,
    pub provider_implausible_durations: u64,
    pub bookmarks_dropped: u64,
    pub log_messages_dropped: u64,
}
