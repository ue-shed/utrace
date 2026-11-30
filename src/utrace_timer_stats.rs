//! Exact CPU timer aggregation over a retained monotonic timeline range.
//!
//! Aggregation consumes every matching interval. Only the sorted response rows
//! are bounded, so returned timer values stay exact even when the response is
//! truncated.

use serde::{Deserialize, Serialize};

use crate::utrace_timeline::CpuTimelineIndexInfo;

pub(crate) const MAX_AGGREGATED_TIMER_IDENTITIES: usize = 100_000;
pub(crate) const MAX_TIMER_STATS_ROWS: usize = 10_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum TimerGrouping {
    #[default]
    Identity,
    Timer,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CpuTimerStatsQuery {
    pub group_by: TimerGrouping,
    pub start_cycle: Option<u64>,
    pub end_cycle: Option<u64>,
    pub thread_id: Option<u16>,
    pub search: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CpuTimerStatsResult {
    pub index: CpuTimelineIndexInfo,
    pub begin_cycle: u64,
    pub end_cycle: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    pub interval_count: u64,
    pub distinct_timer_count: u64,
    /// True when the source index or sorted response row set was bounded.
    pub truncated: bool,
    /// Lossy indexes (`--min-scope-us`): true when summaries of the scopes
    /// too short to store were added to the stored scopes' statistics, and
    /// prorated for pages only partly inside the range. Counts and times are
    /// then estimates. Absent (false) when every value is from stored scopes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approximate: bool,
    pub timers: Vec<CpuTimerStatsRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CpuTimerStatsRow {
    pub spec_id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_id: Option<u32>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_name: Option<String>,
    /// Intervals overlapping the selected half-open range.
    pub overlap_count: u64,
    /// Intervals whose begin cycle falls inside the selected half-open range.
    pub begin_count: u64,
    /// Sum of each interval's intersection with the selected range.
    pub clipped_inclusive_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipped_inclusive_seconds: Option<f64>,
    /// Clipped inclusive time minus the clipped time of direct children on
    /// the same thread, counting children that a search filter excluded.
    pub clipped_self_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipped_self_seconds: Option<f64>,
}

/// Estimated statistics of one timer's scopes that a lossy index dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DroppedEstimate {
    pub count: f64,
    pub inclusive_cycles: f64,
    pub self_cycles: f64,
}

/// Additions for scopes a lossy index did not store, keyed by spec id:
/// dropped scopes add to their own timer, and the time of dropped direct
/// children comes off the self time of their kept enclosing timer.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TimerCorrections {
    pub dropped: rustc_hash::FxHashMap<u32, DroppedEstimate>,
    pub hidden: rustc_hash::FxHashMap<u32, f64>,
}

impl TimerCorrections {
    pub(crate) fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.hidden.is_empty()
    }
}

/// `part * numerator / denominator` rounded half up, for `numerator <=
/// denominator`. Falls back to floating point when the exact product
/// overflows, which file-provided cycles could make it do. The whole part
/// is exact, so running shares always end at `part`.
pub(crate) fn rounded_share(part: u128, numerator: u128, denominator: u128) -> u128 {
    if numerator >= denominator {
        return part;
    }
    part.checked_mul(numerator)
        .and_then(|product| product.checked_mul(2))
        .and_then(|product| product.checked_add(denominator))
        .map_or_else(
            || (part as f64 * (numerator as f64 / denominator as f64)).round() as u128,
            |product| product / (2 * denominator),
        )
        .min(part)
}

/// `value` rounded to the nearest whole cycle or count.
pub(crate) fn round_estimate(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.round() as u64
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TimerStatsAccumulator {
    pub overlap_count: u64,
    pub begin_count: u64,
    pub clipped_inclusive_cycles: u64,
    pub clipped_self_cycles: u64,
}
