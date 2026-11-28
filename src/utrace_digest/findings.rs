//! Candidate problems computed from the exhaustive in-memory tables.
//!
//! Each finding is one repeatable move from a hand investigation: compare a
//! fast regime with a slow one, spot a scope that dominates a thread, spot a
//! scope recursing into itself, spot a thread that mostly waits, spot workers
//! idling while a frame thread is saturated, spot frames far above their
//! regime, spot log points firing at high rates. Findings are computed
//! before any table is cut down for output, so they never depend on which
//! rows were emitted.
//!
//! Every threshold is a named constant below, documented in
//! `docs/utrace-digest.md`, and reported with the finding it fired for, next
//! to the observed value. Each finding also says what would falsify it.
//! Conservative thresholds are deliberate: a short list an agent can trust
//! beats a long one it learns to ignore.

use std::fmt::Write as _;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::GameFrame;
use super::annotations::Annotations;
use super::compare::{
    MATERIAL_MIN_FRACTION, MATERIAL_MIN_MS, RateUnit, SCOPE_MIN_DELTA_MS, SCOPE_MIN_RELATIVE,
    ScopeChange, ScopeMove, SpanComparison, SpanSide, ThreadSide, compare_spans, is_material,
};
use super::model::{ALL_WORKERS, Regime, ThreadRole, Variability};
use super::regimes::{is_variable, jitter, nearest_rank};
use super::round_ms;
use super::scopes::{ScopeAggregate, ScopeClass};
use super::tables::{self, ReportContext, ThreadLabel};
use crate::utrace::LogVerbosity;

/// A regime shift is `high` when the mean frame time moved by at least this
/// fraction of the faster regime's mean.
pub const REGIME_SHIFT_HIGH_FRACTION: f64 = 0.20;
/// A Work-class scope dominates when its self time is at least this share of
/// its thread's traced time in a span...
pub const DOMINANT_MIN_SHARE: f64 = 0.20;
/// ...and at least this many ms per frame (per second without frames).
pub const DOMINANT_MIN_MS: f64 = 1.0;
/// A dominant scope is `high` from this share.
pub const DOMINANT_HIGH_SHARE: f64 = 0.30;
/// Self-nesting depth (open occurrences of one scope on one thread's stack)
/// that counts as deep recursion.
pub const DEEP_RECURSION_MIN_DEPTH: u32 = 16;
/// The outermost call of a deep recursion must last at least this long...
pub const DEEP_RECURSION_MIN_MS: f64 = 1.0;
/// ...and at least this share of its regime's median frame time. Task
/// schedulers routinely nest short retraction scopes dozens deep.
pub const DEEP_RECURSION_MIN_FRAME_SHARE: f64 = 0.05;
/// A thread mostly waits when waiting-class scopes hold at least this share
/// of its traced time...
pub const WAITING_MIN_SHARE: f64 = 0.40;
/// ...and it is traced for at least this share of the span.
pub const WAITING_MIN_TRACED_SHARE: f64 = 0.50;
/// A thread is saturated when its busy time is at least this share of the
/// span.
pub const SATURATED_MIN_BUSY_SHARE: f64 = 0.90;
/// Workers idle when their busy cores are at most this share of the number
/// of worker threads...
pub const IDLE_WORKERS_MAX_SHARE: f64 = 0.10;
/// ...and there are at least this many worker threads.
pub const IDLE_WORKERS_MIN_THREADS: usize = 4;
/// An outlier frame takes at least this multiple of its regime's median...
pub const OUTLIER_MIN_RATIO: f64 = 2.0;
/// ...and at least this many ms above it.
pub const OUTLIER_MIN_EXCESS_MS: f64 = 4.0;
/// Outlier frames are `medium` when at least this share of the regime's
/// frames are outliers (enough to move its p99).
pub const OUTLIER_MEDIUM_SHARE: f64 = 0.01;
/// Outlier frames whose scopes are probed against their regime.
pub const MAX_PROBED_FRAMES: usize = 3;
/// Outlier frames listed per regime.
pub const MAX_LISTED_OUTLIERS: usize = 5;
/// A log point repeats when it fires at least this many times in range...
pub const LOG_MIN_COUNT: u64 = 100;
/// ...at a rate of at least this many messages per second.
pub const LOG_MIN_PER_SECOND: f64 = 10.0;
/// A fixed multiple of a scope's calls is claimed only when it holds exactly
/// in every regime, with at least this many regimes...
pub const LOG_MULTIPLE_MIN_SPANS: usize = 3;
/// ...at least this many calls of the scope in range...
pub const LOG_MULTIPLE_MIN_CALLS: u64 = 20;
/// ...and a factor no larger than this.
pub const LOG_MULTIPLE_MAX_FACTOR: u64 = 16;
/// Matching scopes listed for a log multiple.
const MAX_LOG_MULTIPLE_SCOPES: usize = 3;
/// Scope names carried in `look.scopes`.
const MAX_LOOK_SCOPES: usize = 5;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FindingSection {
    /// Most severe first, then by `score_ms`.
    pub findings: Vec<Finding>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finding {
    #[serde(flatten)]
    pub detail: FindingDetail,
    pub severity: Severity,
    /// Frame time the finding implicates, in ms per frame (per second without
    /// frames); 0 for findings that are not about time. Orders findings of
    /// equal severity.
    pub score_ms: f64,
    pub statement: String,
    pub look: LookAt,
    pub thresholds: Vec<ThresholdCheck>,
    pub falsified_by: String,
}

/// Where to look next in the capture.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LookAt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime: Option<usize>,
    pub start_cycle: u64,
    pub end_cycle: u64,
    /// `<start_cycle>:<end_cycle>`, ready for the slicer's `--window` flag.
    pub window: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ThresholdTest {
    AtLeast,
    AtMost,
}

/// One threshold a finding passed, with the value it observed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ThresholdCheck {
    pub name: &'static str,
    pub test: ThresholdTest,
    pub limit: f64,
    pub observed: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RegimeShare {
    pub regime: usize,
    pub share: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NamedRate {
    pub name: String,
    pub ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SaturatedThread {
    pub thread: String,
    pub busy_share: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RegimeCores {
    pub regime: usize,
    pub busy_cores: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OutlierFrame {
    pub frame: usize,
    pub frame_ms: f64,
    pub ratio: f64,
    pub start_cycle: u64,
    pub end_cycle: u64,
}

/// One frame compared against its regime's per-frame mean.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FrameProbe {
    pub frame: usize,
    pub comparison: SpanComparison,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ThreadScope {
    pub thread: String,
    pub scope: String,
}

/// What a log point's count is an exact multiple of.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "of", rename_all = "snake_case")]
pub enum MultipleOf {
    /// Whole game frames in each regime.
    GameFrames,
    /// Calls of each listed scope in each regime; nested scopes often share
    /// call counts, so several can match.
    ScopeCalls {
        scopes: Vec<ThreadScope>,
        matching_scopes: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogMultiple {
    /// Messages per frame or per call, the same in every regime.
    pub factor: u64,
    pub regimes: usize,
    #[serde(flatten)]
    pub of: MultipleOf,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingDetail {
    /// Two regimes with materially different median frame time, and the
    /// scopes that account for the mean-frame-time change.
    RegimeShift {
        from_regime: usize,
        to_regime: usize,
        adjacent: bool,
        from_median_ms: f64,
        to_median_ms: f64,
        comparison: SpanComparison,
    },
    DominantScope {
        thread: String,
        scope: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        regime: Option<usize>,
        unit: RateUnit,
        self_ms: f64,
        share_of_traced: f64,
        /// Every regime where the scope crossed the threshold.
        regimes: Vec<RegimeShare>,
    },
    DeepRecursion {
        thread: String,
        scope: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        regime: Option<usize>,
        depth: u32,
        /// True when the thread overflowed the tracked stack depth, so the
        /// real depth may be larger.
        depth_is_lower_bound: bool,
        outermost_ms: f64,
        start_cycle: u64,
        end_cycle: u64,
    },
    Waiting {
        thread: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        regime: Option<usize>,
        unit: RateUnit,
        waiting_share: f64,
        waiting_ms: f64,
        top_waiting_scopes: Vec<NamedRate>,
        /// The thread whose frames are counted (the game thread).
        frame_thread: bool,
        /// A game, render or RHI thread saturated in the same span: evidence,
        /// not proof, of what this thread waits on.
        #[serde(skip_serializing_if = "Option::is_none")]
        saturated: Option<SaturatedThread>,
        regimes: Vec<RegimeShare>,
    },
    IdleWorkers {
        #[serde(skip_serializing_if = "Option::is_none")]
        regime: Option<usize>,
        worker_threads: usize,
        busy_cores: f64,
        saturated: SaturatedThread,
        regimes: Vec<RegimeCores>,
    },
    OutlierFrames {
        regime: usize,
        regime_median_ms: f64,
        regime_frames: usize,
        outlier_frames: usize,
        worst: Vec<OutlierFrame>,
        probes: Vec<FrameProbe>,
    },
    LogRepetition {
        category: String,
        verbosity: LogVerbosity,
        format: String,
        count: u64,
        per_second: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        per_frame: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        multiple: Option<LogMultiple>,
    },
}

/// Outlier frames found before the CPU pass, so the worst can be probed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct OutlierPlan {
    /// `(regime, frame)` in frame order.
    candidates: Vec<(usize, usize)>,
    /// Probed frame indices, ascending.
    pub(super) probed: Vec<usize>,
}

/// Find outlier frames in steady regimes. Chaotic (variable) regimes are
/// skipped: a frame twice a chaotic median is ordinary there.
pub(super) fn plan_outliers(
    durations: &[u64],
    regime_spans: &[(usize, usize)],
    frequency: u64,
) -> OutlierPlan {
    let excess_cycles = OUTLIER_MIN_EXCESS_MS * frequency as f64 / 1_000.0;
    let mut candidates = Vec::new();
    let mut ranked = Vec::new();
    for (regime, &(first, count)) in regime_spans.iter().enumerate() {
        let run = &durations[first..first + count];
        if run.is_empty() || is_variable(jitter(run)) {
            continue;
        }
        let mut sorted = run.to_vec();
        sorted.sort_unstable();
        let median = nearest_rank(&sorted, 0.5) as f64;
        for (offset, duration) in run.iter().enumerate() {
            let duration = *duration as f64;
            if duration >= OUTLIER_MIN_RATIO * median && duration - median >= excess_cycles {
                candidates.push((regime, first + offset));
                ranked.push((duration / median.max(1.0), first + offset));
            }
        }
    }
    ranked.sort_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
    let mut probed = ranked
        .into_iter()
        .take(MAX_PROBED_FRAMES)
        .map(|(_, frame)| frame)
        .collect::<Vec<_>>();
    probed.sort_unstable();
    OutlierPlan { candidates, probed }
}

/// Everything the findings pass reads. Segment `s` is regime `s` when the
/// range holds regimes; with no frames there is one segment and no regime.
pub(super) struct FindingContext<'a> {
    pub(super) frequency: u64,
    pub(super) range: (u64, u64),
    pub(super) frames: &'a [GameFrame],
    pub(super) durations: &'a [u64],
    pub(super) regimes: &'a [Regime],
    pub(super) segment_sides: &'a [SpanSide<'a>],
    /// The whole range; equal to the single segment without regimes.
    pub(super) range_side: &'a SpanSide<'a>,
    pub(super) aggregate: &'a ScopeAggregate,
    pub(super) labels: &'a FxHashMap<u16, ThreadLabel>,
    pub(super) outliers: &'a OutlierPlan,
    /// Parallel to `outliers.probed`.
    pub(super) probe_sides: &'a [SpanSide<'a>],
    pub(super) annotations: &'a Annotations,
    pub(super) worker_threads: usize,
}

impl FindingContext<'_> {
    fn ms(&self, cycles: u64) -> f64 {
        cycles as f64 * 1_000.0 / self.frequency as f64
    }

    fn regime(&self, segment: usize) -> Option<usize> {
        (segment < self.regimes.len()).then_some(segment)
    }

    fn segment_bounds(&self, segment: usize) -> (u64, u64) {
        match self.regimes.get(segment) {
            Some(regime) => (regime.start_cycle, regime.end_cycle),
            None => self.range,
        }
    }

    fn look(
        &self,
        thread: Option<&str>,
        scopes: Vec<String>,
        regime: Option<usize>,
        (start_cycle, end_cycle): (u64, u64),
    ) -> LookAt {
        LookAt {
            thread: thread.map(str::to_owned),
            scopes,
            regime,
            start_cycle,
            end_cycle,
            window: format!("{start_cycle}:{end_cycle}"),
        }
    }
}

/// What the digest pass hands the findings: the exhaustive aggregate and the
/// frame and regime layout it was split by.
pub(super) struct DigestPass<'a> {
    pub(super) range: (u64, u64),
    pub(super) frames: &'a [GameFrame],
    pub(super) durations: &'a [u64],
    /// `(first frame, frame count)` per regime.
    pub(super) regime_spans: &'a [(usize, usize)],
    pub(super) regimes: &'a [Regime],
    pub(super) aggregate: &'a ScopeAggregate,
    pub(super) labels: &'a FxHashMap<u16, ThreadLabel>,
    pub(super) context: &'a ReportContext<'a>,
    pub(super) outliers: &'a OutlierPlan,
    pub(super) annotations: &'a Annotations,
}

/// Unrounded mean of frame durations in milliseconds.
fn mean_frame_ms(durations: &[u64], frequency: u64) -> Option<f64> {
    (!durations.is_empty()).then(|| {
        let total = durations
            .iter()
            .map(|duration| u128::from(*duration))
            .sum::<u128>();
        total as f64 * 1_000.0 / frequency as f64 / durations.len() as f64
    })
}

/// Build the exhaustive comparison sides from the digest pass and compute
/// every finding.
pub(super) fn from_pass(pass: &DigestPass<'_>) -> FindingSection {
    let frequency = pass.context.frequency;
    let segment_sides = (0..pass.aggregate.segments.count())
        .map(|segment| {
            let mean = pass.regime_spans.get(segment).and_then(|&(first, count)| {
                mean_frame_ms(&pass.durations[first..first + count], frequency)
            });
            tables::span_side(
                pass.aggregate,
                pass.labels,
                Some(segment),
                pass.context,
                mean,
            )
        })
        .collect::<Vec<_>>();
    let range_side = tables::span_side(
        pass.aggregate,
        pass.labels,
        None,
        pass.context,
        mean_frame_ms(pass.durations, frequency),
    );
    let probe_sides = (0..pass.outliers.probed.len())
        .map(|window| tables::probe_side(pass.aggregate, pass.labels, window, frequency))
        .collect::<Vec<_>>();
    compute(&FindingContext {
        frequency,
        range: pass.range,
        frames: pass.frames,
        durations: pass.durations,
        regimes: pass.regimes,
        segment_sides: &segment_sides,
        range_side: &range_side,
        aggregate: pass.aggregate,
        labels: pass.labels,
        outliers: pass.outliers,
        probe_sides: &probe_sides,
        annotations: pass.annotations,
        worker_threads: pass
            .labels
            .values()
            .filter(|label| label.role == ThreadRole::Worker)
            .count(),
    })
}

/// Per-unit normaliser of a side: frames, or seconds without frames.
fn unit_of(side: &SpanSide<'_>) -> (RateUnit, f64) {
    if side.frames > 0 {
        (RateUnit::PerFrame, side.frames as f64)
    } else {
        (
            RateUnit::PerSecond,
            (side.span_ms / 1_000.0).max(f64::MIN_POSITIVE),
        )
    }
}

fn unit_text(unit: RateUnit) -> &'static str {
    match unit {
        RateUnit::PerFrame => "ms/frame",
        _ => "ms/s",
    }
}

fn regime_text(regime: Option<usize>) -> String {
    regime.map_or_else(
        || "the range".to_owned(),
        |regime| format!("regime #{regime}"),
    )
}

fn check(name: &'static str, test: ThresholdTest, limit: f64, observed: f64) -> ThresholdCheck {
    ThresholdCheck {
        name,
        test,
        limit,
        observed: round_ms(observed),
    }
}

/// Busiest game, render or RHI thread other than `except` at or above
/// `SATURATED_MIN_BUSY_SHARE` of the span.
fn saturated_thread(side: &SpanSide<'_>, except: Option<&str>) -> Option<SaturatedThread> {
    if side.span_ms <= 0.0 {
        return None;
    }
    side.threads
        .iter()
        .filter(|thread| {
            matches!(
                thread.role,
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
            ) && Some(thread.thread) != except
        })
        .map(|thread| (thread, thread.busy_ms() / side.span_ms))
        .filter(|(_, share)| *share >= SATURATED_MIN_BUSY_SHARE)
        .max_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| right.0.thread.cmp(left.0.thread))
        })
        .map(|(thread, share)| SaturatedThread {
            thread: thread.thread.to_owned(),
            busy_share: round_ms(share),
        })
}

/// Compute every finding, most severe first.
pub(super) fn compute(context: &FindingContext<'_>) -> FindingSection {
    let mut findings = Vec::new();
    regime_shifts(context, &mut findings);
    dominant_scopes(context, &mut findings);
    deep_recursion(context, &mut findings);
    waiting(context, &mut findings);
    idle_workers(context, &mut findings);
    outlier_frames(context, &mut findings);
    log_repetition(context, &mut findings);
    findings.sort_by(|left, right| {
        right
            .severity
            .cmp(&left.severity)
            .then_with(|| right.score_ms.total_cmp(&left.score_ms))
    });
    FindingSection { findings }
}

/// Short list of the attributed scopes for a statement.
fn moves_text(moves: &[ScopeMove], count: usize) -> String {
    moves
        .iter()
        .take(count)
        .map(|change| {
            let tag = match change.change {
                ScopeChange::New => " new",
                ScopeChange::Vanished => " vanished",
                _ => "",
            };
            format!("{} {:+.1}{tag}", change.scope, change.self_delta_ms)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn regime_shifts(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    let count = context.regimes.len();
    if count < 2 || context.segment_sides.len() != count {
        return;
    }
    // Variable regimes' per-frame means are dominated by a few long frames,
    // so steady regimes are compared with the next steady regime, skipping
    // variable ones in between. With fewer than two steady regimes every
    // adjacent pair is compared.
    let steady = (0..count)
        .filter(|index| context.regimes[*index].variability == Variability::Steady)
        .collect::<Vec<_>>();
    let pairs = if steady.len() >= 2 {
        steady
            .windows(2)
            .map(|pair| (pair[0], pair[1]))
            .collect::<Vec<_>>()
    } else {
        (0..count - 1).map(|index| (index, index + 1)).collect()
    };
    for (from, to) in pairs {
        let adjacent = to == from + 1;
        let (from_regime, to_regime) = (&context.regimes[from], &context.regimes[to]);
        let (from_median, to_median) = (from_regime.frame_time.p50_ms, to_regime.frame_time.p50_ms);
        if !is_material(from_median, to_median) {
            continue;
        }
        let comparison = compare_spans(&context.segment_sides[from], &context.segment_sides[to]);
        let Some(change) = comparison.mean_frame_change_ms else {
            continue;
        };
        let faster_mean = from_regime
            .frame_time
            .mean_ms
            .min(to_regime.frame_time.mean_ms);
        let severity = if change.abs() >= REGIME_SHIFT_HIGH_FRACTION * faster_mean {
            Severity::High
        } else {
            Severity::Medium
        };
        let slower = if to_regime.frame_time.mean_ms >= from_regime.frame_time.mean_ms {
            to
        } else {
            from
        };
        let mut statement = format!(
            "Median frame time {} from {from_median:.1} ms in regime #{from} to {to_median:.1} ms in regime #{to} (mean {change:+.1} ms/frame)",
            if to_median > from_median {
                "rose"
            } else {
                "fell"
            },
        );
        let mut thread = None;
        let mut scopes = Vec::new();
        if let Some(attribution) = &comparison.attribution {
            let _ = write!(
                statement,
                "; on {} the listed scopes account for {:+.1} ms/frame",
                attribution.thread, attribution.listed_ms
            );
            if !attribution.scopes.is_empty() {
                let _ = write!(statement, ": {}", moves_text(&attribution.scopes, 4));
            }
            let _ = write!(
                statement,
                "; other scopes {:+.1}, untraced {:+.1}",
                attribution.other_scopes_ms, attribution.untraced_ms
            );
            thread = Some(attribution.thread.clone());
            scopes = attribution
                .scopes
                .iter()
                .take(MAX_LOOK_SCOPES)
                .map(|change| change.scope.clone())
                .collect();
        }
        let observed = (to_median - from_median).abs();
        findings.push(Finding {
            severity,
            score_ms: round_ms(change.abs()),
            statement,
            look: context.look(
                thread.as_deref(),
                scopes,
                Some(slower),
                context.segment_bounds(slower),
            ),
            thresholds: vec![
                check("material_min_ms", ThresholdTest::AtLeast, MATERIAL_MIN_MS, observed),
                check(
                    "material_min_fraction",
                    ThresholdTest::AtLeast,
                    MATERIAL_MIN_FRACTION,
                    observed / from_median.abs().max(f64::MIN_POSITIVE),
                ),
                check(
                    "scope_min_delta_ms",
                    ThresholdTest::AtLeast,
                    SCOPE_MIN_DELTA_MS,
                    SCOPE_MIN_DELTA_MS,
                ),
                check(
                    "scope_min_relative",
                    ThresholdTest::AtLeast,
                    SCOPE_MIN_RELATIVE,
                    SCOPE_MIN_RELATIVE,
                ),
            ],
            falsified_by: format!(
                "Per-frame self time of the listed scopes on the regimes' representative frames (selected windows) not differing by roughly the stated amounts, or a remainder (other scopes, untraced, span edges) larger than the listed total. Regimes are change points in frame time, so the regime #{from} and #{to} medians are themselves the evidence for the step."
            ),
            detail: FindingDetail::RegimeShift {
                from_regime: from,
                to_regime: to,
                adjacent,
                from_median_ms: from_median,
                to_median_ms: to_median,
                comparison,
            },
        });
    }
}

fn dominant_scopes(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    // (thread, scope) -> [(segment, share, self per unit, unit)]
    let mut hits = FxHashMap::<(&str, &str), Vec<(usize, f64, f64, RateUnit)>>::default();
    for (segment, side) in context.segment_sides.iter().enumerate() {
        let (unit, norm) = unit_of(side);
        for thread in side.threads.iter().filter(|thread| {
            matches!(
                thread.role,
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
            ) && thread.traced_ms > 0.0
        }) {
            for row in thread
                .rows
                .iter()
                .filter(|row| row.class == ScopeClass::Work)
            {
                let share = row.self_ms / thread.traced_ms;
                let per_unit = row.self_ms / norm;
                if share >= DOMINANT_MIN_SHARE && per_unit >= DOMINANT_MIN_MS {
                    hits.entry((thread.thread, row.name))
                        .or_default()
                        .push((segment, share, per_unit, unit));
                }
            }
        }
    }
    let mut hits = hits.into_iter().collect::<Vec<_>>();
    hits.sort_by(|left, right| left.0.cmp(&right.0));
    for ((thread, scope), segments) in hits {
        let &(segment, share, self_ms, unit) = segments
            .iter()
            .max_by(|left, right| left.1.total_cmp(&right.1).then(right.0.cmp(&left.0)))
            .expect("at least one hit");
        let regime = context.regime(segment);
        findings.push(Finding {
            severity: if share >= DOMINANT_HIGH_SHARE {
                Severity::High
            } else {
                Severity::Medium
            },
            score_ms: round_ms(self_ms),
            statement: format!(
                "{scope} holds {:.0}% of {thread} self time in {} ({self_ms:.1} {})",
                share * 100.0,
                regime_text(regime),
                unit_text(unit),
            ),
            look: context.look(
                Some(thread),
                vec![scope.to_owned()],
                regime,
                context.segment_bounds(segment),
            ),
            thresholds: vec![
                check("dominant_min_share", ThresholdTest::AtLeast, DOMINANT_MIN_SHARE, share),
                check("dominant_min_ms", ThresholdTest::AtLeast, DOMINANT_MIN_MS, self_ms),
            ],
            falsified_by: format!(
                "The scope's self time (not inclusive) being a small share of {thread}'s traced time in a slice of {}; self time excludes children, so a scope can be dominant only through its own body.",
                regime_text(regime)
            ),
            detail: FindingDetail::DominantScope {
                thread: thread.to_owned(),
                scope: scope.to_owned(),
                regime,
                unit,
                self_ms: round_ms(self_ms),
                share_of_traced: round_ms(share),
                regimes: segments
                    .iter()
                    .filter_map(|(segment, share, _, _)| {
                        context.regime(*segment).map(|regime| RegimeShare {
                            regime,
                            share: round_ms(*share),
                        })
                    })
                    .collect(),
            },
        });
    }
}

fn deep_recursion(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    for (thread_id, thread) in &context.aggregate.threads {
        let label = &context.labels[thread_id];
        // Deepest call per scope across segments; longest breaks ties.
        let mut deepest = FxHashMap::<u32, (u32, super::scopes::RecursionRecord)>::default();
        for (&(local, segment), record) in &thread.recursion {
            if record.depth < DEEP_RECURSION_MIN_DEPTH {
                continue;
            }
            let slot = deepest.entry(local).or_insert((segment, *record));
            let key =
                |record: &super::scopes::RecursionRecord| (record.depth, record.end - record.start);
            if (key(record), std::cmp::Reverse(segment)) > (key(&slot.1), std::cmp::Reverse(slot.0))
            {
                *slot = (segment, *record);
            }
        }
        let mut deepest = deepest.into_iter().collect::<Vec<_>>();
        deepest.sort_by_key(|(local, _)| *local);
        for (local, (segment, record)) in deepest {
            let segment = segment as usize;
            let scope = context.aggregate.names.name(thread.local_name(local));
            let regime = context.regime(segment);
            let outermost_ms = context.ms(record.end - record.start);
            let reference_ms = context
                .regimes
                .get(segment)
                .map(|regime| regime.frame_time.p50_ms);
            let min_ms = DEEP_RECURSION_MIN_MS
                .max(DEEP_RECURSION_MIN_FRAME_SHARE * reference_ms.unwrap_or(0.0));
            if outermost_ms < min_ms {
                continue;
            }
            let severity = match reference_ms {
                Some(median) if outermost_ms >= median => Severity::High,
                _ => Severity::Medium,
            };
            let frames = context
                .segment_sides
                .get(segment)
                .map_or(0, |side| side.frames);
            let lower_bound = thread.stack_overflow_scopes > 0;
            findings.push(Finding {
                severity,
                score_ms: round_ms(if frames > 0 {
                    outermost_ms / frames as f64
                } else {
                    0.0
                }),
                statement: format!(
                    "{scope} nests inside itself {}{} deep on {} in {}; the outermost call lasts {outermost_ms:.1} ms",
                    if lower_bound { "at least " } else { "" },
                    record.depth,
                    label.name,
                    regime_text(regime),
                ),
                look: context.look(
                    Some(&label.name),
                    vec![scope.to_owned()],
                    regime,
                    (record.start, record.end),
                ),
                thresholds: vec![
                    check(
                        "deep_recursion_min_depth",
                        ThresholdTest::AtLeast,
                        f64::from(DEEP_RECURSION_MIN_DEPTH),
                        f64::from(record.depth),
                    ),
                    check(
                        "deep_recursion_min_ms",
                        ThresholdTest::AtLeast,
                        round_ms(min_ms),
                        outermost_ms,
                    ),
                ],
                falsified_by: format!(
                    "A slice of the window whose call tree shows {scope} open fewer than {DEEP_RECURSION_MIN_DEPTH} times at once on {}. Depth counts every open occurrence on the thread's stack, directly nested or through other scopes.",
                    label.name
                ),
                detail: FindingDetail::DeepRecursion {
                    thread: label.name.clone(),
                    scope: scope.to_owned(),
                    regime,
                    depth: record.depth,
                    depth_is_lower_bound: lower_bound,
                    outermost_ms: round_ms(outermost_ms),
                    start_cycle: record.start,
                    end_cycle: record.end,
                },
            });
        }
    }
}

fn waiting_share(thread: &ThreadSide<'_>, span_ms: f64) -> Option<f64> {
    (span_ms > 0.0
        && thread.traced_ms > 0.0
        && thread.traced_ms >= WAITING_MIN_TRACED_SHARE * span_ms)
        .then(|| thread.waiting_ms / thread.traced_ms)
}

fn waiting(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    // thread -> [(segment, share, waiting per unit, saturated partner)]
    type Hit = (usize, f64, f64, Option<SaturatedThread>);
    let mut hits = Vec::<(&str, ThreadRole, Vec<Hit>)>::new();
    for (segment, side) in context.segment_sides.iter().enumerate() {
        let (_, norm) = unit_of(side);
        for thread in side.threads.iter().filter(|thread| {
            matches!(
                thread.role,
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
            )
        }) {
            let Some(share) = waiting_share(thread, side.span_ms) else {
                continue;
            };
            if share < WAITING_MIN_SHARE {
                continue;
            }
            let saturated = saturated_thread(side, Some(thread.thread));
            // A render or RHI thread waiting while nothing is saturated is
            // ordinary pipelining slack.
            if thread.role != ThreadRole::Game && saturated.is_none() {
                continue;
            }
            let hit = (segment, share, thread.waiting_ms / norm, saturated);
            match hits.iter_mut().find(|(name, _, _)| *name == thread.thread) {
                Some((_, _, list)) => list.push(hit),
                None => hits.push((thread.thread, thread.role, vec![hit])),
            }
        }
    }
    for (thread, role, list) in hits {
        // Headline the slowest steady regime: variable regimes' per-frame
        // values are dominated by a few long frames.
        let rank = |segment: usize| {
            context.regimes.get(segment).map_or((true, 0.0), |regime| {
                (
                    regime.variability == Variability::Steady,
                    regime.frame_time.p50_ms,
                )
            })
        };
        let (segment, share, waiting_ms, saturated) = list
            .iter()
            .max_by(|left, right| {
                let (left_rank, right_rank) = (rank(left.0), rank(right.0));
                left_rank
                    .0
                    .cmp(&right_rank.0)
                    .then(left_rank.1.total_cmp(&right_rank.1))
                    .then(right.0.cmp(&left.0))
            })
            .cloned()
            .expect("at least one hit");
        let side = &context.segment_sides[segment];
        let (unit, norm) = unit_of(side);
        let regime = context.regime(segment);
        let mut top = side
            .threads
            .iter()
            .find(|candidate| candidate.thread == thread)
            .map(|thread| {
                thread
                    .rows
                    .iter()
                    .filter(|row| row.class == ScopeClass::Waiting)
                    .map(|row| (row.name, row.self_ms / norm))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        top.sort_by(|left, right| right.1.total_cmp(&left.1).then(left.0.cmp(right.0)));
        top.truncate(2);
        let frame_thread = role == ThreadRole::Game;
        let severity = match (frame_thread, &saturated) {
            (true, Some(_)) => Severity::High,
            (true, None) => Severity::Medium,
            (false, _) => Severity::Low,
        };
        let mut statement = format!(
            "{thread} waits {:.0}% of its traced time in {} ({waiting_ms:.1} {}",
            share * 100.0,
            regime_text(regime),
            unit_text(unit),
        );
        if let Some((name, _)) = top.first() {
            let _ = write!(statement, ", mostly {name}");
        }
        statement.push(')');
        match (&saturated, frame_thread) {
            (Some(partner), _) => {
                let _ = write!(
                    statement,
                    "; {} is {:.0}% busy in the same span, so it is the likely bottleneck",
                    partner.thread,
                    partner.busy_share * 100.0
                );
            }
            (None, true) => statement.push_str(
                "; no game, render or RHI thread is saturated, so the frame is paced by something untraced (a frame-rate cap, vsync, the GPU or I/O)",
            ),
            (None, false) => {}
        }
        let mut thresholds = vec![
            check(
                "waiting_min_share",
                ThresholdTest::AtLeast,
                WAITING_MIN_SHARE,
                share,
            ),
            check(
                "waiting_min_traced_share",
                ThresholdTest::AtLeast,
                WAITING_MIN_TRACED_SHARE,
                side.threads
                    .iter()
                    .find(|candidate| candidate.thread == thread)
                    .map_or(0.0, |thread| thread.traced_ms / side.span_ms),
            ),
        ];
        if let Some(partner) = &saturated {
            thresholds.push(check(
                "saturated_min_busy_share",
                ThresholdTest::AtLeast,
                SATURATED_MIN_BUSY_SHARE,
                partner.busy_share,
            ));
        }
        let mut scopes = top
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect::<Vec<_>>();
        scopes.truncate(MAX_LOOK_SCOPES);
        findings.push(Finding {
            severity,
            score_ms: round_ms(waiting_ms),
            statement,
            look: context.look(Some(thread), scopes, regime, context.segment_bounds(segment)),
            thresholds,
            falsified_by: format!(
                "Waiting is classified by scope name (see workers.waiting_rule). Falsified if the listed waiting scopes do real work inline{}.",
                if saturated.is_some() {
                    ", or if a slice of the window shows the saturated thread idle while this thread waits"
                } else {
                    ""
                }
            ),
            detail: FindingDetail::Waiting {
                thread: thread.to_owned(),
                regime,
                unit,
                waiting_share: round_ms(share),
                waiting_ms: round_ms(waiting_ms),
                top_waiting_scopes: top
                    .into_iter()
                    .map(|(name, ms)| NamedRate {
                        name: name.to_owned(),
                        ms: round_ms(ms),
                    })
                    .collect(),
                frame_thread,
                saturated,
                regimes: list
                    .iter()
                    .filter_map(|(segment, share, _, _)| {
                        context.regime(*segment).map(|regime| RegimeShare {
                            regime,
                            share: round_ms(*share),
                        })
                    })
                    .collect(),
            },
        });
    }
}

fn idle_workers(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    if context.worker_threads < IDLE_WORKERS_MIN_THREADS {
        return;
    }
    let max_cores = IDLE_WORKERS_MAX_SHARE * context.worker_threads as f64;
    let busy_cores = |side: &SpanSide<'_>| {
        side.threads
            .iter()
            .find(|thread| thread.role == ThreadRole::Worker && thread.thread == ALL_WORKERS)
            .map_or(0.0, |workers| {
                workers.busy_ms() / side.span_ms.max(f64::MIN_POSITIVE)
            })
    };
    let mut hits = Vec::new();
    for (segment, side) in context.segment_sides.iter().enumerate() {
        let cores = busy_cores(side);
        if cores <= max_cores {
            if let Some(saturated) = saturated_thread(side, None) {
                hits.push((segment, cores, saturated));
            }
        }
    }
    // The whole range when it qualifies, else the qualifying regime with the
    // fewest busy worker cores.
    let range_cores = busy_cores(context.range_side);
    let range_hit = (range_cores <= max_cores)
        .then(|| saturated_thread(context.range_side, None))
        .flatten();
    let (regime, cores, saturated, bounds, scope_text) = match range_hit {
        Some(saturated) => (
            None,
            range_cores,
            saturated,
            context.range,
            "the range".to_owned(),
        ),
        None => {
            let Some((segment, cores, saturated)) = hits
                .iter()
                .min_by(|left, right| left.1.total_cmp(&right.1).then(left.0.cmp(&right.0)))
                .cloned()
            else {
                return;
            };
            let regime = context.regime(segment);
            (
                regime,
                cores,
                saturated,
                context.segment_bounds(segment),
                regime_text(regime),
            )
        }
    };
    findings.push(Finding {
        severity: Severity::Medium,
        score_ms: 0.0,
        statement: format!(
            "{} worker threads do {cores:.2} cores of work together in {scope_text} while {} is {:.0}% busy",
            context.worker_threads,
            saturated.thread,
            saturated.busy_share * 100.0
        ),
        look: context.look(Some(&saturated.thread), Vec::new(), regime, bounds),
        thresholds: vec![
            check(
                "idle_workers_max_cores",
                ThresholdTest::AtMost,
                round_ms(max_cores),
                cores,
            ),
            check(
                "idle_workers_min_threads",
                ThresholdTest::AtLeast,
                IDLE_WORKERS_MIN_THREADS as f64,
                context.worker_threads as f64,
            ),
            check(
                "saturated_min_busy_share",
                ThresholdTest::AtLeast,
                SATURATED_MIN_BUSY_SHARE,
                saturated.busy_share,
            ),
        ],
        falsified_by: format!(
            "Worker scopes that are not instrumented: busy cores count only traced worker scopes, so untraced worker work would raise them. Also falsified if {}'s busy time is mostly work that cannot run off-thread.",
            saturated.thread
        ),
        detail: FindingDetail::IdleWorkers {
            regime,
            worker_threads: context.worker_threads,
            busy_cores: round_ms(cores),
            saturated,
            regimes: hits
                .iter()
                .filter_map(|(segment, cores, _)| {
                    context.regime(*segment).map(|regime| RegimeCores {
                        regime,
                        busy_cores: round_ms(*cores),
                    })
                })
                .collect(),
        },
    });
}

fn outlier_frames(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    let mut by_regime = FxHashMap::<usize, Vec<usize>>::default();
    for &(regime, frame) in &context.outliers.candidates {
        by_regime.entry(regime).or_default().push(frame);
    }
    let mut by_regime = by_regime.into_iter().collect::<Vec<_>>();
    by_regime.sort_by_key(|(regime, _)| *regime);
    for (regime_index, frames) in by_regime {
        let Some(regime) = context.regimes.get(regime_index) else {
            continue;
        };
        if regime.variability != Variability::Steady {
            continue;
        }
        let median_ms = regime.frame_time.p50_ms;
        let mut worst = frames
            .iter()
            .map(|&frame| {
                let frame_ms = context.ms(context.durations[frame]);
                OutlierFrame {
                    frame,
                    frame_ms: round_ms(frame_ms),
                    ratio: round_ms(frame_ms / median_ms.max(f64::MIN_POSITIVE)),
                    start_cycle: context.frames[frame].begin,
                    end_cycle: context.frames[frame].end,
                }
            })
            .collect::<Vec<_>>();
        let excess = worst
            .iter()
            .map(|frame| frame.frame_ms - median_ms)
            .sum::<f64>();
        worst.sort_by(|left, right| {
            right
                .frame_ms
                .total_cmp(&left.frame_ms)
                .then(left.frame.cmp(&right.frame))
        });
        worst.truncate(MAX_LISTED_OUTLIERS);
        let probes = context
            .outliers
            .probed
            .iter()
            .zip(context.probe_sides)
            .filter(|(frame, _)| frames.contains(frame))
            .map(|(frame, side)| FrameProbe {
                frame: *frame,
                comparison: compare_spans(
                    &rest_of_span(&context.segment_sides[regime_index], side),
                    side,
                ),
            })
            .collect::<Vec<_>>();
        let share = frames.len() as f64 / regime.frame_count.max(1) as f64;
        let top = &worst[0];
        let mut statement = format!(
            "{} of {} frames in regime #{regime_index} take at least {OUTLIER_MIN_RATIO}x its median {median_ms:.1} ms; worst is frame {} at {:.1} ms",
            frames.len(),
            regime.frame_count,
            top.frame,
            top.frame_ms
        );
        let mut thread = None;
        let mut scopes = Vec::new();
        if let Some(attribution) = probes
            .iter()
            .find(|probe| probe.frame == top.frame)
            .and_then(|probe| probe.comparison.attribution.as_ref())
        {
            if !attribution.scopes.is_empty() {
                let _ = write!(
                    statement,
                    "; against the regime mean it spent {} on {}",
                    moves_text(&attribution.scopes, 3),
                    attribution.thread
                );
            }
            thread = Some(attribution.thread.clone());
            scopes = attribution
                .scopes
                .iter()
                .take(MAX_LOOK_SCOPES)
                .map(|change| change.scope.clone())
                .collect();
        }
        findings.push(Finding {
            severity: if share >= OUTLIER_MEDIUM_SHARE {
                Severity::Medium
            } else {
                Severity::Low
            },
            score_ms: round_ms(excess / regime.frame_count.max(1) as f64),
            statement,
            look: context.look(
                thread.as_deref(),
                scopes,
                Some(regime_index),
                (top.start_cycle, top.end_cycle),
            ),
            thresholds: vec![
                check("outlier_min_ratio", ThresholdTest::AtLeast, OUTLIER_MIN_RATIO, top.ratio),
                check(
                    "outlier_min_excess_ms",
                    ThresholdTest::AtLeast,
                    OUTLIER_MIN_EXCESS_MS,
                    top.frame_ms - median_ms,
                ),
                check(
                    "outlier_medium_share",
                    ThresholdTest::AtLeast,
                    OUTLIER_MEDIUM_SHARE,
                    share,
                ),
            ],
            falsified_by: "The frame table's durations for the listed frames. The probe compares one frame with the regime's per-frame mean, so a scope that is bursty by design can differ without being the cause.".to_owned(),
            detail: FindingDetail::OutlierFrames {
                regime: regime_index,
                regime_median_ms: median_ms,
                regime_frames: regime.frame_count,
                outlier_frames: frames.len(),
                worst,
                probes,
            },
        });
    }
}

/// `span` without the frame `probe` covers, so a probed frame is compared
/// with the other frames of its regime rather than a mean that includes it.
/// The probe lies inside the span, so every probe value is part of the
/// span's; tiny negative differences from float rounding are clamped.
fn rest_of_span<'a>(span: &SpanSide<'a>, probe: &SpanSide<'a>) -> SpanSide<'a> {
    let frames = span.frames.saturating_sub(probe.frames);
    if frames == 0 {
        return span.clone();
    }
    let mut rest = span.clone();
    rest.frames = frames;
    rest.span_ms = (span.span_ms - probe.span_ms).max(0.0);
    rest.mean_frame_ms = match (span.mean_frame_ms, probe.mean_frame_ms) {
        (Some(mean), Some(frame)) => Some(
            ((mean * span.frames as f64 - frame * probe.frames as f64) / frames as f64).max(0.0),
        ),
        (mean, _) => mean,
    };
    for thread in &mut rest.threads {
        let Some(probed) = probe
            .threads
            .iter()
            .find(|candidate| candidate.thread == thread.thread)
        else {
            continue;
        };
        thread.traced_ms = (thread.traced_ms - probed.traced_ms).max(0.0);
        thread.waiting_ms = (thread.waiting_ms - probed.waiting_ms).max(0.0);
        thread.looking_for_work_ms =
            (thread.looking_for_work_ms - probed.looking_for_work_ms).max(0.0);
        let probed_rows = probed
            .rows
            .iter()
            .map(|row| (row.name, row))
            .collect::<FxHashMap<_, _>>();
        for row in &mut thread.rows {
            if let Some(probed) = probed_rows.get(row.name) {
                row.self_ms = (row.self_ms - probed.self_ms).max(0.0);
                row.calls = row.calls.saturating_sub(probed.calls);
            }
        }
        // Rows left with nothing are absent from the rest of the span.
        thread
            .rows
            .retain(|row| row.calls > 0 || row.self_ms > 1e-9);
    }
    rest
}

/// Log message counts grouped like the digest's log section, per segment.
struct LogGroup {
    category: String,
    verbosity: LogVerbosity,
    format: String,
    per_segment: Vec<u64>,
    total: u64,
}

fn log_groups(context: &FindingContext<'_>) -> Vec<LogGroup> {
    let segments = &context.aggregate.segments;
    let bounds = segments.bounds();
    let (start, end) = context.range;
    let mut by_point = FxHashMap::<u64, Vec<u64>>::default();
    for message in &context.annotations.log_messages {
        if message.cycle < start || message.cycle >= end {
            continue;
        }
        let segment = bounds
            .partition_point(|bound| *bound <= message.cycle)
            .saturating_sub(1)
            .min(segments.count() - 1);
        by_point
            .entry(message.log_point)
            .or_insert_with(|| vec![0; segments.count()])[segment] += 1;
    }
    let mut groups = FxHashMap::<(String, u8, String), LogGroup>::default();
    for (log_point, counts) in by_point {
        let (category, verbosity, format) = super::log_group_key(context.annotations, log_point);
        let group = groups
            .entry((category.clone(), verbosity as u8, format.clone()))
            .or_insert_with(|| LogGroup {
                category,
                verbosity,
                format,
                per_segment: vec![0; counts.len()],
                total: 0,
            });
        for (slot, count) in group.per_segment.iter_mut().zip(&counts) {
            *slot += count;
        }
        group.total += counts.iter().sum::<u64>();
    }
    let mut groups = groups.into_values().collect::<Vec<_>>();
    groups.sort_by(|left, right| {
        right
            .total
            .cmp(&left.total)
            .then_with(|| left.category.cmp(&right.category))
            .then_with(|| left.format.cmp(&right.format))
    });
    groups
}

/// The smallest factor `m` with `counts[s] == m * other[s]` in every segment.
fn exact_factor(counts: &[u64], other: &[u64]) -> Option<u64> {
    if other.iter().sum::<u64>() < LOG_MULTIPLE_MIN_CALLS || other.contains(&0) {
        return None;
    }
    let factor = counts[0] / other[0];
    ((1..=LOG_MULTIPLE_MAX_FACTOR).contains(&factor)
        && counts
            .iter()
            .zip(other)
            .all(|(count, other)| *count == factor * other))
    .then_some(factor)
}

/// Game frames, else scopes, whose per-segment count times one factor equals
/// `counts` exactly in every segment. Requires `LOG_MULTIPLE_MIN_SPANS`
/// segments and no dropped log messages.
fn log_multiple(context: &FindingContext<'_>, counts: &[u64]) -> Option<LogMultiple> {
    if counts.len() < LOG_MULTIPLE_MIN_SPANS || context.annotations.log_messages_dropped > 0 {
        return None;
    }
    let frames = context
        .regimes
        .iter()
        .map(|regime| regime.frame_count as u64)
        .collect::<Vec<_>>();
    if let Some(factor) = exact_factor(counts, &frames) {
        return Some(LogMultiple {
            factor,
            regimes: counts.len(),
            of: MultipleOf::GameFrames,
        });
    }
    let segments = context.aggregate.segments.count();
    let mut matches = Vec::<(u64, String, String)>::new();
    let mut worker_calls = FxHashMap::<super::scopes::NameId, Vec<u64>>::default();
    let mut test = |thread: &str, scope: &str, calls: &[u64]| {
        if let Some(factor) = exact_factor(counts, calls) {
            matches.push((factor, thread.to_owned(), scope.to_owned()));
        }
    };
    for (thread_id, thread) in &context.aggregate.threads {
        let label = &context.labels[thread_id];
        for (local, name) in thread.local_names.iter().enumerate() {
            let calls = thread.totals[local * segments..(local + 1) * segments]
                .iter()
                .map(|totals| totals.calls)
                .collect::<Vec<_>>();
            if label.role == ThreadRole::Worker {
                let slot = worker_calls
                    .entry(*name)
                    .or_insert_with(|| vec![0; segments]);
                for (sum, calls) in slot.iter_mut().zip(&calls) {
                    *sum += calls;
                }
            } else {
                test(&label.name, context.aggregate.names.name(*name), &calls);
            }
        }
    }
    let mut workers = worker_calls.into_iter().collect::<Vec<_>>();
    workers.sort_by_key(|(name, _)| *name);
    for (name, calls) in workers {
        test(ALL_WORKERS, context.aggregate.names.name(name), &calls);
    }
    if matches.is_empty() {
        return None;
    }
    // Prefer the smallest factor: it is the most specific claim.
    matches.sort();
    let factor = matches[0].0;
    let same = matches
        .into_iter()
        .filter(|(candidate, _, _)| *candidate == factor)
        .collect::<Vec<_>>();
    Some(LogMultiple {
        factor,
        regimes: counts.len(),
        of: MultipleOf::ScopeCalls {
            matching_scopes: same.len(),
            scopes: same
                .into_iter()
                .take(MAX_LOG_MULTIPLE_SCOPES)
                .map(|(_, thread, scope)| ThreadScope { thread, scope })
                .collect(),
        },
    })
}

fn log_repetition(context: &FindingContext<'_>, findings: &mut Vec<Finding>) {
    let seconds = context.ms(context.range.1.saturating_sub(context.range.0)) / 1_000.0;
    if seconds <= 0.0 {
        return;
    }
    let frames = context.durations.len();
    let regimes = context.regimes.len();
    for group in log_groups(context) {
        let per_second = group.total as f64 / seconds;
        if group.total < LOG_MIN_COUNT || per_second < LOG_MIN_PER_SECOND {
            continue;
        }
        let multiple = if regimes >= LOG_MULTIPLE_MIN_SPANS {
            log_multiple(context, &group.per_segment)
        } else {
            None
        };
        let per_frame = (frames > 0).then(|| group.total as f64 / frames as f64);
        let mut statement = format!(
            "{} {:?} \"{}\" fires {} times in range ({per_second:.0}/s",
            group.category, group.verbosity, group.format, group.total
        );
        if let Some(per_frame) = per_frame {
            let _ = write!(statement, ", {per_frame:.1}/frame");
        }
        statement.push(')');
        let mut scopes = Vec::new();
        let mut thread = None;
        match multiple.as_ref().map(|multiple| (multiple, &multiple.of)) {
            Some((multiple, MultipleOf::GameFrames)) => {
                let _ = write!(
                    statement,
                    "; in every one of the {} regimes it fires exactly {} times per game frame",
                    multiple.regimes, multiple.factor
                );
            }
            Some((
                multiple,
                MultipleOf::ScopeCalls {
                    scopes: matched,
                    matching_scopes,
                },
            )) => {
                let first = &matched[0];
                let _ = write!(
                    statement,
                    "; in every one of the {} regimes it fires exactly {} times per call of {} on {}",
                    multiple.regimes, multiple.factor, first.scope, first.thread
                );
                if *matching_scopes > 1 {
                    let _ = write!(statement, " ({matching_scopes} scopes share that count)");
                }
                scopes = matched.iter().map(|scope| scope.scope.clone()).collect();
                thread = Some(first.thread.clone());
            }
            None => {}
        }
        let mut thresholds = vec![
            check(
                "log_min_count",
                ThresholdTest::AtLeast,
                LOG_MIN_COUNT as f64,
                group.total as f64,
            ),
            check(
                "log_min_per_second",
                ThresholdTest::AtLeast,
                LOG_MIN_PER_SECOND,
                per_second,
            ),
        ];
        if let Some(multiple) = &multiple {
            thresholds.push(check(
                "log_multiple_min_spans",
                ThresholdTest::AtLeast,
                LOG_MULTIPLE_MIN_SPANS as f64,
                multiple.regimes as f64,
            ));
        }
        findings.push(Finding {
            severity: if multiple.is_some() {
                Severity::Medium
            } else {
                Severity::Low
            },
            score_ms: 0.0,
            statement,
            look: context.look(thread.as_deref(), scopes, None, context.range),
            thresholds,
            falsified_by: if multiple.is_some() {
                "Another capture in which the message count is not the same multiple of the scope's calls in every regime. An exact match across regimes is unlikely by chance but is a count coincidence, not a call-stack link.".to_owned()
            } else {
                "The rate is a count over the range; falsified only if log messages were dropped (decode.log_messages_dropped) or the range is wrong.".to_owned()
            },
            detail: FindingDetail::LogRepetition {
                category: group.category,
                verbosity: group.verbosity,
                format: group.format,
                count: group.total,
                per_second: round_ms(per_second),
                per_frame: per_frame.map(round_ms),
                multiple,
            },
        });
    }
}

#[cfg(test)]
mod tests;
