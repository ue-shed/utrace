//! Query inputs and bounded, serializable query results.

use serde::Serialize;

use crate::utrace::LogVerbosity;

/// Default and hard caps on returned rows.
pub const DEFAULT_ROW_LIMIT: usize = 20;
pub const MAX_ROW_LIMIT: usize = 10_000;
/// Enclosing scopes listed per scope instance.
pub const DEFAULT_MAX_ANCESTORS: usize = 32;

/// A half-open cycle range `[start, end)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct CycleRange {
    pub start_cycle: u64,
    pub end_cycle: u64,
}

impl CycleRange {
    #[must_use]
    pub const fn new(start_cycle: u64, end_cycle: u64) -> Self {
        Self {
            start_cycle,
            end_cycle,
        }
    }

    /// Timer-statistics overlap: a scope counts when it intersects the range
    /// or is an empty scope strictly inside it.
    #[must_use]
    pub fn overlaps(self, begin: u64, end: u64) -> bool {
        begin < self.end_cycle && end > self.start_cycle
    }

    pub(crate) fn clip(self, begin: u64, end: u64) -> u64 {
        end.min(self.end_cycle)
            .saturating_sub(begin.max(self.start_cycle))
    }
}

/// Frame type recorded by `BeginFrame`/`EndFrame` markers.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FrameType {
    Game,
    Rendering,
    Other(u8),
}

impl FrameType {
    #[must_use]
    pub const fn from_wire(value: u8) -> Self {
        match value {
            0 => Self::Game,
            1 => Self::Rendering,
            other => Self::Other(other),
        }
    }

    #[must_use]
    pub const fn wire(self) -> u8 {
        match self {
            Self::Game => 0,
            Self::Rendering => 1,
            Self::Other(other) => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct FrameRecord {
    pub frame_type: FrameType,
    pub frame_number: u64,
    pub begin_cycle: u64,
    pub end_cycle: u64,
    pub duration_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

/// Which scope a scope query is about.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScopeSelector {
    /// Exact timer name.
    Name(String),
    /// Case-insensitive substring of the timer name.
    Contains(String),
    SpecId(u32),
}

/// Spec ids a selector resolved to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ScopeMatch {
    pub spec_ids: Vec<u32>,
    pub names: Vec<String>,
    /// Scopes of the matched specs begun anywhere in the trace.
    pub trace_begin_count: u64,
    /// Pages the postings list for the matched specs.
    pub postings_page_count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceQuery {
    pub scope: ScopeSelector,
    /// Instances overlapping this range; whole trace when `None`.
    pub range: Option<CycleRange>,
    pub thread_id: Option<u16>,
    pub limit: usize,
    pub max_ancestors: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScopeInstance {
    pub thread_id: u16,
    pub spec_id: u32,
    pub name: String,
    pub begin_cycle: u64,
    pub end_cycle: u64,
    pub duration_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// False when the scope never ended; `end_cycle` is then the trace end.
    pub terminated: bool,
    /// Number of enclosing scopes on the same thread.
    pub depth: u32,
    /// Enclosing scope names, outermost first, nearest `max_ancestors` kept.
    pub ancestors: Vec<String>,
    pub ancestors_truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InstancesResult {
    pub scope: ScopeMatch,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<CycleRange>,
    pub instance_count: u64,
    pub total_duration_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_duration_ms: Option<f64>,
    /// True when fewer instances are listed than matched.
    pub truncated: bool,
    /// Longest first.
    pub instances: Vec<ScopeInstance>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ButterflyQuery {
    pub scope: ScopeSelector,
    pub range: Option<CycleRange>,
    pub thread_id: Option<u16>,
    pub limit: usize,
}

/// One caller or callee of the selected scope.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EdgeRow {
    /// `None` for a scope with no enclosing scope on its thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<u32>,
    pub name: String,
    pub count: u64,
    /// Callers: time of the selected scope under this caller. Callees: time
    /// of this callee directly under the selected scope. Clipped to the range.
    pub inclusive_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inclusive_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ButterflyResult {
    pub scope: ScopeMatch,
    pub range: CycleRange,
    pub instance_count: u64,
    pub inclusive_cycles: u64,
    pub self_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inclusive_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_ms: Option<f64>,
    pub caller_count: u64,
    pub callers_truncated: bool,
    pub callers: Vec<EdgeRow>,
    pub callee_count: u64,
    pub callees_truncated: bool,
    pub callees: Vec<EdgeRow>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallTreeQuery {
    pub range: CycleRange,
    pub thread_id: u16,
    pub max_depth: usize,
    pub max_children: usize,
    pub max_nodes: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallTreeNode {
    pub spec_id: u32,
    pub name: String,
    pub count: u64,
    pub inclusive_cycles: u64,
    pub self_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inclusive_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_ms: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<CallTreeNode>,
    /// Children not listed because of the depth, width or node bounds.
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted_children: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted_inclusive_cycles: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallTreeResult {
    pub range: CycleRange,
    pub thread_id: u16,
    pub thread_name: String,
    /// Clipped time of top-level scopes in the range.
    pub inclusive_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inclusive_ms: Option<f64>,
    /// Distinct call paths with time in the range.
    pub node_count: u64,
    pub returned_nodes: u64,
    pub truncated: bool,
    pub roots: Vec<CallTreeNode>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BookmarkRow {
    pub cycle: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BookmarksResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<CycleRange>,
    pub bookmark_count: u64,
    pub truncated: bool,
    pub bookmarks: Vec<BookmarkRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogRow {
    pub cycle: u64,
    pub category: String,
    pub verbosity: LogVerbosity,
    /// Format string; arguments are not stored in format version 1.
    pub format: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogsResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<CycleRange>,
    pub message_count: u64,
    pub truncated: bool,
    pub messages: Vec<LogRow>,
}

pub(crate) fn cycles_ms(cycles: u64, frequency: Option<u64>) -> Option<f64> {
    frequency.map(|frequency| cycles as f64 * 1_000.0 / frequency as f64)
}
