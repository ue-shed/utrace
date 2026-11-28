//! One comparison of two spans' scope tables.
//!
//! The regime-shift finding (two regimes of one capture), the outlier-frame
//! probe (one frame against its regime) and `uasset utrace diff` (two runs)
//! all reduce to the same question: which scopes, on which threads, account
//! for a change in frame time? They share this implementation.
//!
//! Scopes are matched by thread name plus scope name. Values are normalised
//! per frame when both sides have frames, otherwise per second. The frame-time
//! change is attributed on the thread that bounds the frame, with an explicit
//! remainder, using an exact identity for each side:
//!
//! ```text
//! mean frame = sum(self per frame) + untraced per frame - span edge per frame
//! ```
//!
//! where the span edge is `span / frames - mean frame` (time at the span's
//! ends outside whole frames). Listed scopes plus the other scopes, the
//! untraced change and the span-edge change therefore add up to the
//! mean-frame-time change.

use rustc_hash::FxHashMap;
use serde::Serialize;

use super::model::ThreadRole;
use super::round_ms;
use super::scopes::ScopeClass;
use super::tables::role_order;

/// Materiality rule from `docs/utrace-comparison-contract.md`.
pub const MATERIAL_MIN_MS: f64 = 0.5;
pub const MATERIAL_MIN_FRACTION: f64 = 0.05;
pub const MATERIALITY_RULE: &str = "material when the change is at least 0.5 ms and at least 5% of the baseline; a materiality rule, not a significance test";

/// A scope is listed as having gained or lost time when its self time per
/// unit moved by at least this much...
pub const SCOPE_MIN_DELTA_MS: f64 = 0.5;
/// ...and by at least this fraction of its larger side.
pub const SCOPE_MIN_RELATIVE: f64 = 0.10;
/// A side counts as absent for `new` and `vanished` when its self time is
/// below this fraction of the other side's and it has fewer than
/// `CALLS_MIN_PER_UNIT` calls per unit (the scope barely ran).
pub const NEGLIGIBLE_FRACTION: f64 = 0.01;
/// Call counts per unit multiplied or collapsed by at least this factor.
pub const CALLS_MIN_RATIO: f64 = 2.0;
/// Call-count changes are considered only when the larger side reaches this
/// many calls per unit...
pub const CALLS_MIN_PER_UNIT: f64 = 1.0;
/// ...and this much self time per unit.
pub const CALLS_MIN_SELF_MS: f64 = 0.1;
pub const MAX_ATTRIBUTED_SCOPES: usize = 8;
pub const MAX_OTHER_THREAD_MOVES: usize = 3;
pub const MAX_CALL_CHANGES: usize = 5;
pub const BOUNDING_RULE: &str = "game, render or RHI thread with the highest busy share (traced time minus waiting and looking-for-work time, over the span) on the slower side";

/// `true` when moving from `baseline` to `candidate` is material.
#[must_use]
pub fn is_material(baseline: f64, candidate: f64) -> bool {
    let delta = (candidate - baseline).abs();
    delta >= MATERIAL_MIN_MS && delta >= MATERIAL_MIN_FRACTION * baseline.abs()
}

/// What an absent scope row means for one table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RowCoverage {
    /// Every scope with any time or calls is listed; absent means zero.
    Exhaustive,
    /// Scopes below `min_ms` over the whole span were omitted.
    AboveThreshold { min_ms: f64 },
    /// Only top rows were kept; an absent scope's value is unknown.
    Bounded,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScopeValue<'a> {
    pub(crate) name: &'a str,
    pub(crate) class: ScopeClass,
    pub(crate) calls: u64,
    pub(crate) self_ms: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ThreadSide<'a> {
    pub(crate) thread: &'a str,
    pub(crate) role: ThreadRole,
    pub(crate) traced_ms: f64,
    pub(crate) waiting_ms: f64,
    pub(crate) looking_for_work_ms: f64,
    pub(crate) coverage: RowCoverage,
    pub(crate) rows: Vec<ScopeValue<'a>>,
}

impl ThreadSide<'_> {
    pub(crate) fn busy_ms(&self) -> f64 {
        (self.traced_ms - self.waiting_ms - self.looking_for_work_ms).max(0.0)
    }
}

/// One side of a comparison: a span with its frame count and thread tables.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SpanSide<'a> {
    pub(crate) frames: usize,
    pub(crate) span_ms: f64,
    /// Mean duration of the whole frames in the span.
    pub(crate) mean_frame_ms: Option<f64>,
    pub(crate) threads: Vec<ThreadSide<'a>>,
}

impl SpanSide<'_> {
    /// The thread that bounds the frame on this side (see `BOUNDING_RULE`).
    pub(crate) fn bounding_thread(&self) -> Option<(&ThreadSide<'_>, f64)> {
        if self.span_ms <= 0.0 {
            return None;
        }
        self.threads
            .iter()
            .filter(|thread| {
                matches!(
                    thread.role,
                    ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
                )
            })
            .map(|thread| (thread, thread.busy_ms() / self.span_ms))
            .max_by(|left, right| {
                left.1
                    .total_cmp(&right.1)
                    .then_with(|| right.0.thread.cmp(left.0.thread))
            })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RateUnit {
    PerFrame,
    /// Used when either side has no whole frames.
    PerSecond,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Baseline,
    Candidate,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpanSummary {
    pub frames: usize,
    pub span_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_frame_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BoundingThread {
    pub thread: String,
    pub side: Side,
    pub busy_share: f64,
    pub rule: &'static str,
}

/// How one scope moved between the sides.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ScopeChange {
    /// Absent or negligible on the baseline side (see `NEGLIGIBLE_FRACTION`),
    /// material on the candidate.
    New,
    /// Material on the baseline side, absent or negligible on the candidate.
    Vanished,
    Gained,
    Lost,
    /// Self time did not move materially but calls per unit multiplied.
    CallsMultiplied,
    /// Self time did not move materially but calls per unit collapsed.
    CallsCollapsed,
}

/// Per-unit values of one scope on one side.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ScopeRate {
    pub self_ms: f64,
    pub calls: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScopeMove {
    pub thread: String,
    pub scope: String,
    pub class: ScopeClass,
    pub change: ScopeChange,
    /// `None` when the scope is absent from that side's table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<ScopeRate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<ScopeRate>,
    /// Candidate minus baseline self time, per unit.
    pub self_delta_ms: f64,
    /// Candidate over baseline calls per unit, when both are non-zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls_ratio: Option<f64>,
    /// An absent side was cut by a row threshold: its true self time per
    /// unit is below this value, not necessarily zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub absent_below_ms: Option<f64>,
}

/// The mean-frame-time change on the bounding thread, split into listed
/// scopes and an explicit remainder. `listed_ms + other_scopes_ms +
/// untraced_ms + span_edge_ms == frame_change_ms` up to rounding.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Attribution {
    pub thread: String,
    pub frame_change_ms: f64,
    pub scopes: Vec<ScopeMove>,
    pub listed_ms: f64,
    /// Self-time change of every scope not listed, including scopes whose
    /// change is unknown because a bounded table omitted them.
    pub other_scopes_ms: f64,
    /// Change in time with no scope open on the thread.
    pub untraced_ms: f64,
    /// Change in span time outside whole frames, with the sign that makes the
    /// parts add up (negative when the span edges grew).
    pub span_edge_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ThreadMoves {
    pub thread: String,
    pub role: ThreadRole,
    pub moves: Vec<ScopeMove>,
}

/// Something the comparison could not establish, reported instead of being
/// treated as zero.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotComparable {
    /// The thread name embeds a capture-local id and cannot match across runs.
    UnnamedThread { side: Side, thread: String },
    /// The thread appears on one side only.
    ThreadMissing { missing_on: Side, thread: String },
    /// Scopes present on one side are absent from the other side's bounded
    /// table, so their change is unknown; it stays inside the remainder.
    BoundedTable {
        bounded_on: Side,
        thread: String,
        scopes: usize,
    },
    /// One side has no whole frames, so values are per second and no
    /// frame-time attribution is made.
    NoFrames { side: Side },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpanComparison {
    pub unit: RateUnit,
    pub baseline: SpanSummary,
    pub candidate: SpanSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_frame_change_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounding_thread: Option<BoundingThread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
    /// Largest material moves on the other matched game, render and RHI
    /// threads and the all-workers table. Threads with role `other` run at
    /// their own rate, so their per-frame values scale with frame length and
    /// are not listed.
    pub other_threads: Vec<ThreadMoves>,
    /// Material call-count changes whose self time did not move materially,
    /// on the same threads as `other_threads` plus the bounding thread.
    pub call_changes: Vec<ScopeMove>,
    pub not_comparable: Vec<NotComparable>,
}

/// One scope matched across the sides, per unit.
#[derive(Clone, Copy, Debug)]
struct ScopeDelta<'a> {
    name: &'a str,
    class: ScopeClass,
    baseline: Option<(f64, f64)>,
    candidate: Option<(f64, f64)>,
    absent_below_ms: Option<f64>,
}

impl ScopeDelta<'_> {
    fn self_ms(side: Option<(f64, f64)>) -> f64 {
        side.map_or(0.0, |(self_ms, _)| self_ms)
    }

    fn calls(side: Option<(f64, f64)>) -> f64 {
        side.map_or(0.0, |(_, calls)| calls)
    }

    fn delta(&self) -> f64 {
        Self::self_ms(self.candidate) - Self::self_ms(self.baseline)
    }

    fn change(&self) -> Option<ScopeChange> {
        let (base, cand) = (Self::self_ms(self.baseline), Self::self_ms(self.candidate));
        let delta = cand - base;
        if delta.abs() >= SCOPE_MIN_DELTA_MS && delta.abs() >= SCOPE_MIN_RELATIVE * base.max(cand) {
            let negligible = |side: Option<(f64, f64)>, other: f64| {
                side.is_none_or(|(self_ms, calls)| {
                    self_ms < NEGLIGIBLE_FRACTION * other && calls < CALLS_MIN_PER_UNIT
                })
            };
            return Some(if negligible(self.baseline, cand) {
                ScopeChange::New
            } else if negligible(self.candidate, base) {
                ScopeChange::Vanished
            } else if delta > 0.0 {
                ScopeChange::Gained
            } else {
                ScopeChange::Lost
            });
        }
        let (base_calls, cand_calls) = (Self::calls(self.baseline), Self::calls(self.candidate));
        if base_calls.max(cand_calls) < CALLS_MIN_PER_UNIT || base.max(cand) < CALLS_MIN_SELF_MS {
            return None;
        }
        if cand_calls >= CALLS_MIN_RATIO * base_calls {
            Some(ScopeChange::CallsMultiplied)
        } else if base_calls >= CALLS_MIN_RATIO * cand_calls {
            Some(ScopeChange::CallsCollapsed)
        } else {
            None
        }
    }

    fn to_move(self, thread: &str, change: ScopeChange) -> ScopeMove {
        let rate = |side: Option<(f64, f64)>| {
            side.map(|(self_ms, calls)| ScopeRate {
                self_ms: round_ms(self_ms),
                calls: round_ms(calls),
            })
        };
        let (base_calls, cand_calls) = (Self::calls(self.baseline), Self::calls(self.candidate));
        ScopeMove {
            thread: thread.to_owned(),
            scope: self.name.to_owned(),
            class: self.class,
            change,
            baseline: rate(self.baseline),
            candidate: rate(self.candidate),
            self_delta_ms: round_ms(self.delta()),
            calls_ratio: (base_calls > 0.0 && cand_calls > 0.0)
                .then(|| round_ms(cand_calls / base_calls)),
            absent_below_ms: self.absent_below_ms.map(round_ms),
        }
    }
}

/// Match the rows of one thread on both sides. Returns the deltas whose
/// value is known and, per side, how many scopes were absent from a bounded
/// table on that side.
fn scope_deltas<'a>(
    baseline: &ThreadSide<'a>,
    candidate: &ThreadSide<'a>,
    base_norm: f64,
    cand_norm: f64,
) -> (Vec<ScopeDelta<'a>>, usize, usize) {
    let mut matched = FxHashMap::<&str, ScopeDelta<'a>>::default();
    for row in &baseline.rows {
        matched.insert(
            row.name,
            ScopeDelta {
                name: row.name,
                class: row.class,
                baseline: Some((row.self_ms / base_norm, row.calls as f64 / base_norm)),
                candidate: None,
                absent_below_ms: None,
            },
        );
    }
    for row in &candidate.rows {
        matched
            .entry(row.name)
            .or_insert(ScopeDelta {
                name: row.name,
                class: row.class,
                baseline: None,
                candidate: None,
                absent_below_ms: None,
            })
            .candidate = Some((row.self_ms / cand_norm, row.calls as f64 / cand_norm));
    }
    let (mut base_unknown, mut cand_unknown) = (0, 0);
    let mut deltas = Vec::with_capacity(matched.len());
    for delta in matched.into_values() {
        let (absent_side, norm, unknown) = match (delta.baseline, delta.candidate) {
            (Some(_), Some(_)) => {
                deltas.push(delta);
                continue;
            }
            (None, _) => (baseline.coverage, base_norm, &mut base_unknown),
            (_, None) => (candidate.coverage, cand_norm, &mut cand_unknown),
        };
        match absent_side {
            RowCoverage::Exhaustive => deltas.push(delta),
            RowCoverage::AboveThreshold { min_ms } => deltas.push(ScopeDelta {
                absent_below_ms: Some(min_ms / norm),
                ..delta
            }),
            RowCoverage::Bounded => *unknown += 1,
        }
    }
    // Largest change first; names break ties so output is deterministic.
    deltas.sort_by(|left, right| {
        right
            .delta()
            .abs()
            .total_cmp(&left.delta().abs())
            .then_with(|| left.name.cmp(right.name))
    });
    (deltas, base_unknown, cand_unknown)
}

/// Compare two spans. `baseline` and `candidate` are labels only: the
/// slower side decides the bounding thread.
pub(crate) fn compare_spans(baseline: &SpanSide<'_>, candidate: &SpanSide<'_>) -> SpanComparison {
    let per_frame = baseline.frames > 0 && candidate.frames > 0;
    let norm = |side: &SpanSide<'_>| {
        if per_frame {
            side.frames as f64
        } else {
            (side.span_ms / 1_000.0).max(f64::MIN_POSITIVE)
        }
    };
    let (base_norm, cand_norm) = (norm(baseline), norm(candidate));
    let mut not_comparable = Vec::new();
    for (side, span) in [(Side::Baseline, baseline), (Side::Candidate, candidate)] {
        if span.frames == 0 {
            not_comparable.push(NotComparable::NoFrames { side });
        }
    }
    let mean_change = match (baseline.mean_frame_ms, candidate.mean_frame_ms) {
        (Some(base), Some(cand)) if per_frame => Some(cand - base),
        _ => None,
    };
    let (slower_side, slower) = if mean_change.is_none_or(|change| change >= 0.0) {
        (Side::Candidate, candidate)
    } else {
        (Side::Baseline, baseline)
    };
    let bounding = slower
        .bounding_thread()
        .map(|(thread, share)| BoundingThread {
            thread: thread.thread.to_owned(),
            side: slower_side,
            busy_share: round_ms(share),
            rule: BOUNDING_RULE,
        });

    let candidates = candidate
        .threads
        .iter()
        .map(|thread| (thread.thread, thread))
        .collect::<FxHashMap<_, _>>();
    let mut pairs = Vec::new();
    for base in &baseline.threads {
        match candidates.get(base.thread) {
            Some(cand) => pairs.push((base, *cand)),
            None => not_comparable.push(NotComparable::ThreadMissing {
                missing_on: Side::Candidate,
                thread: base.thread.to_owned(),
            }),
        }
    }
    let baseline_names = baseline
        .threads
        .iter()
        .map(|thread| thread.thread)
        .collect::<rustc_hash::FxHashSet<_>>();
    for cand in &candidate.threads {
        if !baseline_names.contains(cand.thread) {
            not_comparable.push(NotComparable::ThreadMissing {
                missing_on: Side::Baseline,
                thread: cand.thread.to_owned(),
            });
        }
    }
    pairs.sort_by(|left, right| {
        role_order(left.0.role)
            .cmp(&role_order(right.0.role))
            .then_with(|| left.0.thread.cmp(right.0.thread))
    });

    let mut attribution = None;
    let mut other_threads = Vec::new();
    let mut call_changes = Vec::new();
    for (base, cand) in pairs {
        let (deltas, base_unknown, cand_unknown) = scope_deltas(base, cand, base_norm, cand_norm);
        for (bounded_on, scopes) in [
            (Side::Baseline, base_unknown),
            (Side::Candidate, cand_unknown),
        ] {
            if scopes > 0 {
                not_comparable.push(NotComparable::BoundedTable {
                    bounded_on,
                    thread: base.thread.to_owned(),
                    scopes,
                });
            }
        }
        // Role `other` threads (audio, I/O, ...) run at their own rate.
        let frame_locked = base.role != ThreadRole::Other;
        let mut time_moves = Vec::new();
        for delta in &deltas {
            match delta.change() {
                Some(ScopeChange::CallsMultiplied | ScopeChange::CallsCollapsed) => {
                    if frame_locked {
                        call_changes.push((*delta, base.thread));
                    }
                }
                Some(change) => time_moves.push(delta.to_move(base.thread, change)),
                None => {}
            }
        }
        let is_bounding = bounding
            .as_ref()
            .is_some_and(|bounding| bounding.thread == base.thread);
        match (is_bounding, mean_change) {
            (true, Some(frame_change)) => {
                time_moves.truncate(MAX_ATTRIBUTED_SCOPES);
                // Sum unrounded deltas so the identity holds before rounding.
                let listed_exact = deltas
                    .iter()
                    .filter(|delta| {
                        delta.change().is_some_and(|change| {
                            !matches!(
                                change,
                                ScopeChange::CallsMultiplied | ScopeChange::CallsCollapsed
                            )
                        })
                    })
                    .take(MAX_ATTRIBUTED_SCOPES)
                    .map(ScopeDelta::delta)
                    .sum::<f64>();
                let traced = cand.traced_ms / cand_norm - base.traced_ms / base_norm;
                let untraced = (candidate.span_ms - cand.traced_ms) / cand_norm
                    - (baseline.span_ms - base.traced_ms) / base_norm;
                let edge = |span: &SpanSide<'_>, norm: f64| {
                    span.span_ms / norm - span.mean_frame_ms.unwrap_or(0.0)
                };
                let span_edge = -(edge(candidate, cand_norm) - edge(baseline, base_norm));
                attribution = Some(Attribution {
                    thread: base.thread.to_owned(),
                    frame_change_ms: round_ms(frame_change),
                    scopes: time_moves,
                    listed_ms: round_ms(listed_exact),
                    other_scopes_ms: round_ms(traced - listed_exact),
                    untraced_ms: round_ms(untraced),
                    span_edge_ms: round_ms(span_edge),
                });
            }
            _ => {
                time_moves.truncate(MAX_OTHER_THREAD_MOVES);
                if frame_locked && !time_moves.is_empty() {
                    other_threads.push(ThreadMoves {
                        thread: base.thread.to_owned(),
                        role: base.role,
                        moves: time_moves,
                    });
                }
            }
        }
    }
    call_changes.sort_by(|(left, left_thread), (right, right_thread)| {
        let larger = |delta: &ScopeDelta<'_>| {
            ScopeDelta::self_ms(delta.baseline).max(ScopeDelta::self_ms(delta.candidate))
        };
        larger(right)
            .total_cmp(&larger(left))
            .then_with(|| left_thread.cmp(right_thread))
            .then_with(|| left.name.cmp(right.name))
    });
    let call_changes = call_changes
        .into_iter()
        .take(MAX_CALL_CHANGES)
        .filter_map(|(delta, thread)| delta.change().map(|change| delta.to_move(thread, change)))
        .collect();

    let summary = |span: &SpanSide<'_>| SpanSummary {
        frames: span.frames,
        span_ms: round_ms(span.span_ms),
        mean_frame_ms: span.mean_frame_ms.map(round_ms),
    };
    SpanComparison {
        unit: if per_frame {
            RateUnit::PerFrame
        } else {
            RateUnit::PerSecond
        },
        baseline: summary(baseline),
        candidate: summary(candidate),
        mean_frame_change_ms: mean_change.map(round_ms),
        bounding_thread: bounding,
        attribution,
        other_threads,
        call_changes,
        not_comparable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &'static str, calls: u64, self_ms: f64) -> ScopeValue<'static> {
        ScopeValue {
            name,
            class: ScopeClass::classify(name),
            calls,
            self_ms,
        }
    }

    fn thread(
        name: &'static str,
        role: ThreadRole,
        coverage: RowCoverage,
        rows: Vec<ScopeValue<'static>>,
    ) -> ThreadSide<'static> {
        let traced = rows.iter().map(|row| row.self_ms).sum();
        let waiting = rows
            .iter()
            .filter(|row| row.class == ScopeClass::Waiting)
            .map(|row| row.self_ms)
            .sum();
        ThreadSide {
            thread: name,
            role,
            traced_ms: traced,
            waiting_ms: waiting,
            looking_for_work_ms: 0.0,
            coverage,
            rows,
        }
    }

    fn span(frames: usize, frame_ms: f64, threads: Vec<ThreadSide<'static>>) -> SpanSide<'static> {
        SpanSide {
            frames,
            span_ms: frames as f64 * frame_ms,
            mean_frame_ms: (frames > 0).then_some(frame_ms),
            threads,
        }
    }

    fn sums_to_change(attribution: &Attribution) -> bool {
        let parts = attribution.listed_ms
            + attribution.other_scopes_ms
            + attribution.untraced_ms
            + attribution.span_edge_ms;
        (parts - attribution.frame_change_ms).abs() < 0.005
    }

    #[test]
    fn materiality_needs_both_the_absolute_and_relative_step() {
        assert!(is_material(100.0, 105.0));
        assert!(!is_material(100.0, 104.9));
        assert!(!is_material(5.0, 5.4), "5% but under 0.5 ms");
        assert!(is_material(5.0, 5.5));
        assert!(is_material(10.0, 9.0), "decreases count too");
        assert!(!is_material(10.0, 10.0));
    }

    #[test]
    fn attribution_lists_new_gained_and_lost_scopes_and_adds_up() {
        let exhaustive = RowCoverage::Exhaustive;
        // Baseline: 10 frames of 100 ms, game fully traced.
        let base = span(
            10,
            100.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                exhaustive,
                vec![
                    row("Tick", 10, 600.0),
                    row("Physics", 100, 300.0),
                    row("Old", 10, 100.0),
                ],
            )],
        );
        // Candidate: 10 frames of 150 ms; untraced 50 ms in total.
        let cand = span(
            10,
            150.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                exhaustive,
                vec![
                    row("Tick", 10, 600.0),
                    row("Physics", 500, 700.0),
                    row("Broadcast", 40, 150.0),
                    row("Noise", 10, 2.0),
                ],
            )],
        );
        let comparison = compare_spans(&base, &cand);
        assert_eq!(comparison.unit, RateUnit::PerFrame);
        assert_eq!(comparison.mean_frame_change_ms, Some(50.0));
        let attribution = comparison.attribution.as_ref().expect("game bounds");
        assert_eq!(attribution.thread, "GameThread");
        let listed = attribution
            .scopes
            .iter()
            .map(|m| (m.scope.as_str(), m.change, m.self_delta_ms))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            vec![
                ("Physics", ScopeChange::Gained, 40.0),
                ("Broadcast", ScopeChange::New, 15.0),
                ("Old", ScopeChange::Vanished, -10.0),
            ]
        );
        assert_eq!(attribution.scopes[0].calls_ratio, Some(5.0));
        assert_eq!(attribution.listed_ms, 45.0);
        // Noise (+0.2 ms/frame) is below the scope threshold: in the remainder.
        assert_eq!(attribution.other_scopes_ms, 0.2);
        assert_eq!(attribution.untraced_ms, 4.8);
        assert_eq!(attribution.span_edge_ms, 0.0);
        assert!(sums_to_change(attribution), "{attribution:?}");
    }

    #[test]
    fn identical_sides_report_nothing() {
        let side = span(
            5,
            20.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Exhaustive,
                vec![row("A", 5, 60.0), row("B", 50, 40.0)],
            )],
        );
        let comparison = compare_spans(&side, &side);
        let attribution = comparison.attribution.expect("attribution");
        assert!(attribution.scopes.is_empty());
        assert_eq!(attribution.frame_change_ms, 0.0);
        assert_eq!(
            attribution.listed_ms + attribution.other_scopes_ms + attribution.untraced_ms,
            0.0
        );
        assert!(comparison.other_threads.is_empty());
        assert!(comparison.call_changes.is_empty());
        assert!(comparison.not_comparable.is_empty());
    }

    #[test]
    fn scope_thresholds_fire_just_above_and_not_just_below() {
        let game = |self_ms: f64| {
            span(
                1,
                100.0,
                vec![thread(
                    "GameThread",
                    ThreadRole::Game,
                    RowCoverage::Exhaustive,
                    vec![row("S", 1, self_ms), row("Rest", 1, 100.0 - self_ms)],
                )],
            )
        };
        let moved = |from: f64, to: f64| {
            compare_spans(&game(from), &game(to))
                .attribution
                .unwrap()
                .scopes
                .iter()
                .any(|m| m.scope == "S")
        };
        // 0.5 ms absolute and 10% relative both required.
        assert!(moved(4.0, 4.5));
        assert!(!moved(4.0, 4.49));
        assert!(!moved(40.0, 44.0 - 0.01), "under 10% of the larger side");
        assert!(moved(40.0, 44.5));
    }

    #[test]
    fn call_multiplication_without_time_change_is_reported_separately() {
        let side = |calls: u64| {
            span(
                10,
                100.0,
                vec![thread(
                    "GameThread",
                    ThreadRole::Game,
                    RowCoverage::Exhaustive,
                    vec![row("Cheap", calls, 5.0), row("Rest", 10, 995.0)],
                )],
            )
        };
        let comparison = compare_spans(&side(10), &side(20));
        assert!(comparison.attribution.unwrap().scopes.is_empty());
        assert_eq!(comparison.call_changes.len(), 1);
        assert_eq!(
            comparison.call_changes[0].change,
            ScopeChange::CallsMultiplied
        );
        assert_eq!(comparison.call_changes[0].calls_ratio, Some(2.0));
        let below = compare_spans(&side(10), &side(19));
        assert!(below.call_changes.is_empty());
        // Fewer than one call per frame on both sides: not considered.
        assert!(compare_spans(&side(1), &side(9)).call_changes.is_empty());
        let collapsed = compare_spans(&side(20), &side(10));
        assert_eq!(
            collapsed.call_changes[0].change,
            ScopeChange::CallsCollapsed
        );
    }

    #[test]
    fn bounded_tables_hide_absent_scopes_and_threshold_tables_bound_them() {
        let base = span(
            10,
            100.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Bounded,
                vec![row("Kept", 10, 900.0)],
            )],
        );
        let cand = span(
            10,
            110.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Exhaustive,
                vec![row("Kept", 10, 900.0), row("Maybe", 10, 200.0)],
            )],
        );
        let comparison = compare_spans(&base, &cand);
        let attribution = comparison.attribution.as_ref().unwrap();
        assert!(attribution.scopes.is_empty(), "absent from a bounded table");
        assert_eq!(attribution.other_scopes_ms, 20.0);
        assert!(sums_to_change(attribution));
        assert_eq!(
            comparison.not_comparable,
            vec![NotComparable::BoundedTable {
                bounded_on: Side::Baseline,
                thread: "GameThread".to_owned(),
                scopes: 1
            }]
        );

        let threshold = SpanSide {
            threads: vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::AboveThreshold { min_ms: 1.0 },
                vec![row("Kept", 10, 900.0)],
            )],
            ..base
        };
        let comparison = compare_spans(&threshold, &cand);
        let scopes = &comparison.attribution.as_ref().unwrap().scopes;
        assert_eq!(scopes[0].scope, "Maybe");
        assert_eq!(scopes[0].change, ScopeChange::New);
        assert_eq!(scopes[0].absent_below_ms, Some(0.1));
        assert!(comparison.not_comparable.is_empty());
    }

    #[test]
    fn threads_match_by_name_and_missing_threads_are_reported() {
        let base = span(
            2,
            10.0,
            vec![
                thread(
                    "GameThread",
                    ThreadRole::Game,
                    RowCoverage::Exhaustive,
                    vec![row("A", 2, 20.0)],
                ),
                thread(
                    "AudioThread",
                    ThreadRole::Other,
                    RowCoverage::Exhaustive,
                    vec![row("Mix", 2, 4.0)],
                ),
            ],
        );
        let cand = span(
            2,
            10.0,
            vec![
                thread(
                    "GameThread",
                    ThreadRole::Game,
                    RowCoverage::Exhaustive,
                    vec![row("A", 2, 20.0)],
                ),
                thread(
                    "RenderThread 0",
                    ThreadRole::Render,
                    RowCoverage::Exhaustive,
                    vec![row("A", 2, 8.0)],
                ),
            ],
        );
        let comparison = compare_spans(&base, &cand);
        assert_eq!(
            comparison.not_comparable,
            vec![
                NotComparable::ThreadMissing {
                    missing_on: Side::Candidate,
                    thread: "AudioThread".to_owned()
                },
                NotComparable::ThreadMissing {
                    missing_on: Side::Baseline,
                    thread: "RenderThread 0".to_owned()
                },
            ]
        );
        // "A" on the render thread does not match "A" on the game thread.
        assert!(comparison.attribution.unwrap().scopes.is_empty());
    }

    #[test]
    fn span_edges_and_untraced_time_keep_the_identity_exact() {
        // The baseline span starts 30 ms before its first frame, untraced.
        let mut base = span(
            4,
            50.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Exhaustive,
                vec![row("Work", 4, 200.0)],
            )],
        );
        base.span_ms += 30.0;
        let mut cand = span(
            4,
            60.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Exhaustive,
                vec![row("Work", 4, 230.0)],
            )],
        );
        cand.span_ms += 3.0;
        let attribution = compare_spans(&base, &cand).attribution.unwrap();
        assert_eq!(attribution.frame_change_ms, 10.0);
        assert_eq!(attribution.listed_ms, 7.5);
        assert_eq!(attribution.span_edge_ms, 6.75);
        assert_eq!(attribution.untraced_ms, -4.25);
        assert!(sums_to_change(&attribution), "{attribution:?}");
    }

    #[test]
    fn the_slower_side_chooses_the_bounding_thread() {
        let side = |game_wait: f64, frame_ms: f64| {
            span(
                1,
                frame_ms,
                vec![
                    thread(
                        "GameThread",
                        ThreadRole::Game,
                        RowCoverage::Exhaustive,
                        vec![
                            row("Work", 1, frame_ms - game_wait),
                            row("WaitForTasks", 1, game_wait),
                        ],
                    ),
                    thread(
                        "RenderThread 0",
                        ThreadRole::Render,
                        RowCoverage::Exhaustive,
                        vec![row("Render", 1, frame_ms * 0.8)],
                    ),
                ],
            )
        };
        // Faster baseline is game-bound; slower candidate waits on render.
        let comparison = compare_spans(&side(0.0, 10.0), &side(15.0, 20.0));
        let bounding = comparison.bounding_thread.unwrap();
        assert_eq!(bounding.thread, "RenderThread 0");
        assert_eq!(bounding.side, Side::Candidate);
        assert_eq!(comparison.attribution.unwrap().thread, "RenderThread 0");
        // Swapping the labels keeps the slower side's choice.
        let swapped = compare_spans(&side(15.0, 20.0), &side(0.0, 10.0));
        assert_eq!(swapped.bounding_thread.unwrap().side, Side::Baseline);
    }

    #[test]
    fn spans_without_frames_compare_per_second_without_attribution() {
        let base = span(
            0,
            0.0,
            vec![thread(
                "GameThread",
                ThreadRole::Game,
                RowCoverage::Exhaustive,
                vec![row("A", 2, 20.0)],
            )],
        );
        let base = SpanSide {
            span_ms: 1_000.0,
            ..base
        };
        let mut cand = base.clone();
        cand.threads[0].rows[0].self_ms = 40.0;
        cand.threads[0].traced_ms = 40.0;
        let comparison = compare_spans(&base, &cand);
        assert_eq!(comparison.unit, RateUnit::PerSecond);
        assert!(comparison.attribution.is_none());
        assert_eq!(comparison.other_threads[0].moves[0].self_delta_ms, 20.0);
        assert!(
            comparison
                .not_comparable
                .contains(&NotComparable::NoFrames {
                    side: Side::Baseline
                })
        );
    }
}
